use aether_exec::unix_ms_now;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const AETHER_CLAUDE_ACCOUNT_DIRS_ENV: &str = "AETHER_CLAUDE_ACCOUNT_DIRS";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum SubstrateEvent {
    SessionStart {
        engine: String,
        provider: String,
        model: String,
        workspace: String,
        ledger_path: String,
        job_dir: String,
        ts_ms: u64,
    },
    TurnUsage {
        engine: String,
        step: u64,
        provider: String,
        model: String,
        effort: Option<String>,
        route_reason: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        context_tokens: u64,
        wall_s: f64,
        ts_ms: u64,
    },
    ToolStart {
        engine: String,
        name: String,
        id: String,
        cmd_preview: String,
        ts_ms: u64,
    },
    ToolEnd {
        engine: String,
        name: String,
        id: String,
        is_error: bool,
        ts_ms: u64,
    },
    Heartbeat {
        engine: String,
        phase: String,
        elapsed_s: u64,
        detail: String,
        ts_ms: u64,
    },
    DoneCheck {
        engine: String,
        passed: bool,
        attempt: usize,
        summary: String,
        ts_ms: u64,
    },
    Baton {
        engine: String,
        ordinal: u32,
        ctx_tokens: u64,
        ts_ms: u64,
    },
    AccountFailover {
        engine: String,
        provider: String,
        from_account: String,
        to_account: String,
        reason: String,
        ts_ms: u64,
    },
    SessionEnd {
        engine: String,
        ok: bool,
        turns: u64,
        wall_s: f64,
        error: Option<String>,
        ts_ms: u64,
    },
}

#[derive(Clone)]
pub struct EventSink {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl EventSink {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create events dir: {e}"))?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("open events file {}: {e}", path.display()))?;
        Ok(Self {
            path,
            lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn emit(&self, event: &SubstrateEvent) {
        let Ok(line) = serde_json::to_string(event) else {
            return;
        };
        let _guard = self.lock.lock().unwrap();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn now_ms() -> u64 {
    unix_ms_now()
}

#[derive(Debug, Clone)]
pub struct ClaudeAccountPool {
    dirs: Vec<PathBuf>,
    cooldown_path: PathBuf,
    cursor: usize,
}

impl ClaudeAccountPool {
    pub fn from_dirs(dirs: Vec<PathBuf>, cooldown_path: PathBuf) -> Self {
        let mut clean = Vec::new();
        for d in dirs {
            if !d.as_os_str().is_empty() && !clean.contains(&d) {
                clean.push(d);
            }
        }
        let seed = if clean.is_empty() {
            0
        } else {
            (std::process::id() as usize) % clean.len()
        };
        Self {
            dirs: clean,
            cooldown_path,
            cursor: seed,
        }
    }

    pub fn from_cli_or_env(cli_dirs: &[PathBuf], cooldown_path: PathBuf) -> Self {
        if !cli_dirs.is_empty() {
            return Self::from_dirs(cli_dirs.to_vec(), cooldown_path);
        }
        let env_dirs: Vec<PathBuf> = std::env::var(AETHER_CLAUDE_ACCOUNT_DIRS_ENV)
            .ok()
            .map(|raw| {
                raw.split([',', ':'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        Self::from_dirs(env_dirs, cooldown_path)
    }

    pub fn len(&self) -> usize {
        self.dirs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }

    pub fn pick_next(&mut self) -> Option<PathBuf> {
        if self.is_empty() {
            return None;
        }
        let now = now_epoch_s();
        let cooldowns = read_cooldowns(&self.cooldown_path);
        let n = self.dirs.len();
        for offset in 0..n {
            let idx = (self.cursor + offset) % n;
            let cand = &self.dirs[idx];
            let key = account_key(cand);
            if cooldowns.get(&key).copied().unwrap_or(0) <= now {
                self.cursor = (idx + 1) % n;
                return Some(cand.clone());
            }
        }
        let idx = self.cursor % n;
        self.cursor = (idx + 1) % n;
        Some(self.dirs[idx].clone())
    }

    pub fn report_rate_limit(&self, dir: &Path, cooldown: Duration) {
        let now = now_epoch_s();
        let until = now.saturating_add(cooldown.as_secs().max(1));
        let mut map = read_cooldowns(&self.cooldown_path);
        map.retain(|_, &mut v| v > now);
        map.insert(account_key(dir), until);
        write_cooldowns(&self.cooldown_path, &map);
    }
}

pub fn is_claude_rate_limit_failure(result: Option<&Value>, stderr: &str) -> bool {
    let mut haystack = stderr.to_ascii_lowercase();
    if let Some(r) = result {
        if let Some(status) = r.get("api_error_status") {
            let s = status.to_string();
            if s.contains("429") || s.contains("529") {
                return true;
            }
        }
        if let Some(txt) = r.get("result").and_then(|v| v.as_str()) {
            haystack.push(' ');
            haystack.push_str(&txt.to_ascii_lowercase());
        }
        if let Some(errors) = r.get("errors").and_then(|v| v.as_array()) {
            for e in errors {
                haystack.push(' ');
                haystack.push_str(&e.to_string().to_ascii_lowercase());
            }
        }
    }
    [
        "rate_limit",
        "rate limit",
        "too many requests",
        "overloaded",
        "429",
        "529",
        "quota exceeded",
    ]
    .iter()
    .any(|kw| haystack.contains(kw))
}

fn account_key(dir: &Path) -> String {
    format!("claude-dir:{}", dir.to_string_lossy())
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cooldowns(path: &Path) -> HashMap<String, u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_cooldowns(path: &Path, map: &HashMap<String, u64>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(map) {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".tmp-sub-cd-{}", std::process::id()));
        if let Ok(mut f) = fs::File::create(&tmp) {
            if f.write_all(&bytes).is_ok() {
                let _ = f.sync_all();
                let _ = fs::rename(&tmp, path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn event_sink_emits_unified_jsonl_events() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("substrate.events.jsonl");
        let sink = EventSink::open(&path).unwrap();
        sink.emit(&SubstrateEvent::SessionStart {
            engine: "run".into(),
            provider: "openai".into(),
            model: "m1".into(),
            workspace: "/ws".into(),
            ledger_path: "/ws/ledger.json".into(),
            job_dir: "/ws/jobs".into(),
            ts_ms: 1,
        });
        sink.emit(&SubstrateEvent::DoneCheck {
            engine: "run".into(),
            passed: true,
            attempt: 0,
            summary: "ok".into(),
            ts_ms: 2,
        });
        let raw = fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event"], "session_start");
        assert_eq!(lines[1]["event"], "done_check");
    }

    #[test]
    fn claude_account_pool_rotates_and_skips_rate_limited_dirs() {
        let dir = tempdir().unwrap();
        let cd = dir.path().join("pool-cooldowns.json");
        let a = dir.path().join("acct-a");
        let b = dir.path().join("acct-b");
        let mut pool = ClaudeAccountPool::from_dirs(vec![a.clone(), b.clone()], cd.clone());
        let first = pool.pick_next().unwrap();
        pool.report_rate_limit(&first, Duration::from_secs(60));

        let mut peer = ClaudeAccountPool::from_dirs(vec![a.clone(), b.clone()], cd);
        let picked = peer.pick_next().unwrap();
        assert_ne!(picked, first);
    }
}
