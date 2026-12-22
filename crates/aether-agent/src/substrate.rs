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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    Idle,
    Working,
    Waiting,
    Finished,
    Failed,
}

impl ProgramState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Finished => "finished",
            Self::Failed => "failed",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Idle, Self::Working, Self::Waiting, Self::Finished, Self::Failed]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingReason {
    Permission,
    Auth,
    Question,
}

impl WaitingReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Auth => "auth",
            Self::Question => "question",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::Permission, Self::Auth, Self::Question]
            .into_iter()
            .find(|r| r.as_str() == name)
    }
}

const OSC_7501_PREFIX: &str = "\x1b]7501;";
const OSC_DETAIL_MAX_CHARS: usize = 120;

pub fn format_osc_7501(
    state: ProgramState,
    reason: Option<WaitingReason>,
    detail: Option<&str>,
) -> String {
    let mut out = format!("{OSC_7501_PREFIX}state={}", state.as_str());
    if let (ProgramState::Waiting, Some(reason)) = (state, reason) {
        out.push_str(";reason=");
        out.push_str(reason.as_str());
    }
    let detail: String = detail
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && *c != ';')
        .take(OSC_DETAIL_MAX_CHARS)
        .collect();
    if !detail.is_empty() {
        out.push_str(";detail=");
        out.push_str(&detail);
    }
    out.push('\x07');
    out
}

pub fn parse_osc_7501(raw: &str) -> Option<(ProgramState, Option<WaitingReason>, Option<String>)> {
    let body = raw.strip_prefix(OSC_7501_PREFIX)?;
    let body = body
        .strip_suffix('\x07')
        .or_else(|| body.strip_suffix("\x1b\\"))?;
    if body.chars().any(char::is_control) {
        return None;
    }
    let (mut state, mut reason, mut detail) = (None, None, None);
    for field in body.split(';') {
        let (key, value) = field.split_once('=')?;
        match key {
            "state" => state = Some(ProgramState::from_name(value)?),
            "reason" => reason = Some(WaitingReason::from_name(value)?),
            "detail" => detail = Some(value.to_string()),
            _ => {}
        }
    }
    Some((state?, reason, detail))
}

fn osc_status_enabled_from(aether_env: Option<&str>, rex_env: Option<&str>) -> bool {
    match aether_env {
        Some("1" | "true" | "yes") => true,
        Some("0") => false,
        _ => rex_env.is_some_and(|v| !v.is_empty()),
    }
}

pub fn osc_status_enabled() -> bool {
    let aether = std::env::var_os("AETHER_OSC_STATUS").map(|v| v.to_string_lossy().into_owned());
    let rex = std::env::var_os("REX_SESSION").map(|v| v.to_string_lossy().into_owned());
    osc_status_enabled_from(aether.as_deref(), rex.as_deref())
}

pub fn maybe_emit_osc_7501(
    state: ProgramState,
    reason: Option<WaitingReason>,
    detail: Option<&str>,
) {
    if osc_status_enabled() {
        let seq = format_osc_7501(state, reason, detail);
        let _ = std::io::stderr().lock().write_all(seq.as_bytes());
    }
}

pub struct ProgramStatusGuard {
    engine: &'static str,
    sink: Option<EventSink>,
    finished: bool,
}

impl ProgramStatusGuard {
    pub fn start(engine: &'static str, sink: Option<EventSink>) -> Self {
        let guard = Self {
            engine,
            sink,
            finished: false,
        };
        guard.working();
        guard
    }

    pub fn working(&self) {
        self.report(ProgramState::Working, None, None);
    }

    pub fn waiting_auth(&self, detail: &str) {
        self.report(ProgramState::Waiting, Some(WaitingReason::Auth), Some(detail));
    }

    pub fn finish(mut self, ok: bool, detail: Option<&str>) {
        self.finished = true;
        let state = if ok {
            ProgramState::Finished
        } else {
            ProgramState::Failed
        };
        self.report(state, None, detail);
    }

    fn report(&self, state: ProgramState, reason: Option<WaitingReason>, detail: Option<&str>) {
        match &self.sink {
            Some(sink) => sink.emit(&SubstrateEvent::ProgramStatus {
                engine: self.engine.into(),
                state,
                reason,
                detail: detail.map(str::to_string),
                ts_ms: now_ms(),
            }),
            None => maybe_emit_osc_7501(state, reason, detail),
        }
    }
}

impl Drop for ProgramStatusGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.report(ProgramState::Failed, None, None);
        }
    }
}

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
    KvCacheMiss {
        engine: String,
        step: u64,
        provider: String,
        model: String,
        reason: String,
        expected_cached: u64,
        actual_cached: u64,
        missed_tokens: u64,
        prev_cached: u64,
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
    ProgramStatus {
        engine: String,
        state: ProgramState,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<WaitingReason>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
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
        if let SubstrateEvent::ProgramStatus {
            state,
            reason,
            detail,
            ..
        } = event
        {
            maybe_emit_osc_7501(*state, *reason, detail.as_deref());
        }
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

    pub fn pick_next_healthy(&mut self) -> Option<PathBuf> {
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
        None
    }

    pub fn pick_next(&mut self) -> Option<PathBuf> {
        if let Some(healthy) = self.pick_next_healthy() {
            return Some(healthy);
        }
        if self.is_empty() {
            return None;
        }
        let cooldowns = read_cooldowns(&self.cooldown_path);
        let n = self.dirs.len();
        let best_idx = (0..n)
            .min_by_key(|&offset| {
                let idx = (self.cursor + offset) % n;
                cooldowns
                    .get(&account_key(&self.dirs[idx]))
                    .copied()
                    .unwrap_or(0)
            })
            .map(|offset| (self.cursor + offset) % n)
            .unwrap_or(0);
        self.cursor = (best_idx + 1) % n;
        Some(self.dirs[best_idx].clone())
    }

    pub fn report_rate_limit(&self, dir: &Path, cooldown: Duration) {
        let now = now_epoch_s();
        let until = now.saturating_add(cooldown.as_secs().max(1));
        let mut map = read_cooldowns(&self.cooldown_path);
        map.retain(|_, &mut v| v > now);
        map.insert(account_key(dir), until);
        write_cooldowns(&self.cooldown_path, &map);
    }

    pub fn report_failure(&self, dir: &Path, failure: ClaudeAccountFailure) {
        self.report_rate_limit(dir, failure.cooldown());
    }
}

pub const CLAUDE_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
pub const CLAUDE_AUTH_BILLING_COOLDOWN: Duration = Duration::from_secs(3_600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeAccountFailure {
    RateLimit,
    AuthOrBilling,
}

impl ClaudeAccountFailure {
    pub fn cooldown(self) -> Duration {
        match self {
            Self::RateLimit => CLAUDE_RATE_LIMIT_COOLDOWN,
            Self::AuthOrBilling => CLAUDE_AUTH_BILLING_COOLDOWN,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::AuthOrBilling => "auth_or_billing",
        }
    }
}

fn parse_status_code(v: &Value) -> Option<u16> {
    v.as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
}

fn contains_status_token(haystack: &str, code: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = code.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(code) {
        let idx = start + rel;
        let before_ok = idx == 0
            || (!bytes[idx - 1].is_ascii_alphanumeric()
                && bytes[idx - 1] != b'_'
                && bytes[idx - 1] != b'.');
        let end = idx + needle.len();
        let after_ok = end == bytes.len()
            || (!bytes[end].is_ascii_alphanumeric() && bytes[end] != b'_');
        if before_ok && after_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub fn classify_claude_account_failure(
    result: Option<&Value>,
    stderr: &str,
) -> Option<ClaudeAccountFailure> {
    if let Some(status) = result
        .and_then(|r| r.get("api_error_status"))
        .and_then(parse_status_code)
    {
        if matches!(status, 429 | 529) {
            return Some(ClaudeAccountFailure::RateLimit);
        }
        if matches!(status, 401 | 403) {
            return Some(ClaudeAccountFailure::AuthOrBilling);
        }
    }
    let haystack = claude_failure_text(result, stderr);
    let auth_or_billing_keywords = [
        "plan has ended",
        "past due",
        "past_due",
        "billing",
        "invalid_grant",
        "authentication_error",
        "permission_error",
        "oauth token has expired",
        "token has expired",
        "token expired",
        "not logged in",
        "please run /login",
        "credit balance",
        "subscription has ended",
        "subscription expired",
        "account disabled",
        "account suspended",
    ];
    if auth_or_billing_keywords
        .iter()
        .any(|kw| haystack.contains(kw))
        || contains_status_token(&haystack, "401")
        || contains_status_token(&haystack, "403")
    {
        return Some(ClaudeAccountFailure::AuthOrBilling);
    }
    let rate_limit_keywords = [
        "rate_limit",
        "rate limit",
        "too many requests",
        "overloaded",
        "quota exceeded",
    ];
    if rate_limit_keywords.iter().any(|kw| haystack.contains(kw))
        || contains_status_token(&haystack, "429")
        || contains_status_token(&haystack, "529")
    {
        return Some(ClaudeAccountFailure::RateLimit);
    }
    None
}

pub fn is_claude_auth_failure(result: Option<&Value>, stderr: &str) -> bool {
    classify_claude_account_failure(result, stderr) == Some(ClaudeAccountFailure::AuthOrBilling)
        || is_auth_failure_text(&claude_failure_text(result, stderr))
}

pub fn is_auth_failure_text(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "auth error:",
        "http 401",
        "http 403",
        "authentication_error",
        "invalid api key",
        "invalid x-api-key",
        "oauth token has expired",
        "please run /login",
        "rate limited across all accounts",
    ]
    .iter()
    .any(|kw| text.contains(kw))
}

fn claude_failure_text(result: Option<&Value>, stderr: &str) -> String {
    let mut haystack = stderr.to_ascii_lowercase();
    if let Some(r) = result {
        if let Some(sub) = r.get("subtype").and_then(|v| v.as_str()) {
            haystack.push(' ');
            haystack.push_str(&sub.to_ascii_lowercase());
        }
        if let Some(txt) = r.get("result").and_then(|v| v.as_str()) {
            haystack.push(' ');
            haystack.push_str(&txt.to_ascii_lowercase());
        }
        if let Some(err) = r.get("error") {
            haystack.push(' ');
            haystack.push_str(&err.to_string().to_ascii_lowercase());
        }
        if let Some(errors) = r.get("errors").and_then(|v| v.as_array()) {
            for e in errors {
                haystack.push(' ');
                haystack.push_str(&e.to_string().to_ascii_lowercase());
            }
        }
    }
    haystack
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

    #[test]
    fn classify_claude_account_failure_detects_auth_billing_and_rate_limit() {
        let billing_403 = serde_json::json!({
            "type": "result",
            "is_error": true,
            "api_error_status": 403,
            "result": "Your organization's plan has ended"
        });
        assert_eq!(
            classify_claude_account_failure(Some(&billing_403), ""),
            Some(ClaudeAccountFailure::AuthOrBilling)
        );
        assert_eq!(
            classify_claude_account_failure(None, "API Error: 403 payment is past due"),
            Some(ClaudeAccountFailure::AuthOrBilling)
        );
        assert_eq!(
            classify_claude_account_failure(None, "OAuth error: invalid_grant token expired"),
            Some(ClaudeAccountFailure::AuthOrBilling)
        );
        let auth_401 = serde_json::json!({
            "type": "result",
            "is_error": true,
            "api_error_status": "401",
            "result": "authentication_error"
        });
        assert_eq!(
            classify_claude_account_failure(Some(&auth_401), ""),
            Some(ClaudeAccountFailure::AuthOrBilling)
        );
        assert_eq!(
            classify_claude_account_failure(None, "billing account suspended"),
            Some(ClaudeAccountFailure::AuthOrBilling)
        );
        assert_eq!(
            classify_claude_account_failure(None, "HTTP 429 rate limit exceeded"),
            Some(ClaudeAccountFailure::RateLimit)
        );
        assert_eq!(
            classify_claude_account_failure(None, "overloaded 529"),
            Some(ClaudeAccountFailure::RateLimit)
        );
        assert_eq!(
            classify_claude_account_failure(None, "compile failed at line 1403 in 1.401s"),
            None
        );
        assert!(ClaudeAccountFailure::AuthOrBilling.cooldown() > ClaudeAccountFailure::RateLimit.cooldown());
    }

    #[test]
    fn claude_account_pool_quarantines_auth_billing_failures_and_skips_dead_accounts() {
        let dir = tempdir().unwrap();
        let cd = dir.path().join("pool-cooldowns.json");
        let a = dir.path().join("acct-a");
        let b = dir.path().join("acct-b");
        let c = dir.path().join("acct-c");
        let mut pool =
            ClaudeAccountPool::from_dirs(vec![a.clone(), b.clone(), c.clone()], cd.clone());

        let first = pool.pick_next().unwrap();
        pool.report_failure(&first, ClaudeAccountFailure::AuthOrBilling);
        let second = pool.pick_next_healthy().unwrap();
        assert_ne!(second, first);
        pool.report_failure(&second, ClaudeAccountFailure::RateLimit);
        let third = pool.pick_next_healthy().unwrap();
        assert_ne!(third, first);
        assert_ne!(third, second);
        pool.report_failure(&third, ClaudeAccountFailure::AuthOrBilling);

        assert!(pool.pick_next_healthy().is_none());
        let fallback = pool.pick_next().unwrap();
        assert_eq!(fallback, second);
    }

    #[test]
    fn program_status_serializes_snake_case_and_omits_empty_fields() {
        let waiting = SubstrateEvent::ProgramStatus {
            engine: "run".into(),
            state: ProgramState::Waiting,
            reason: Some(WaitingReason::Auth),
            detail: Some("rate_limit".into()),
            ts_ms: 7,
        };
        assert_eq!(
            serde_json::to_value(&waiting).unwrap(),
            serde_json::json!({
                "event": "program_status",
                "engine": "run",
                "state": "waiting",
                "reason": "auth",
                "detail": "rate_limit",
                "ts_ms": 7
            })
        );
        let idle = SubstrateEvent::ProgramStatus {
            engine: "run".into(),
            state: ProgramState::Idle,
            reason: None,
            detail: None,
            ts_ms: 8,
        };
        assert_eq!(
            serde_json::to_value(&idle).unwrap(),
            serde_json::json!({"event": "program_status", "engine": "run", "state": "idle", "ts_ms": 8})
        );
    }

    #[test]
    fn osc_7501_roundtrips_every_state_reason_and_terminator() {
        let states = [
            ProgramState::Idle,
            ProgramState::Working,
            ProgramState::Waiting,
            ProgramState::Finished,
            ProgramState::Failed,
        ];
        let reasons = [
            None,
            Some(WaitingReason::Permission),
            Some(WaitingReason::Auth),
            Some(WaitingReason::Question),
        ];
        for state in states {
            for reason in reasons {
                let bel = format_osc_7501(state, reason, Some("a b=c"));
                let st = format!("{}\x1b\\", bel.strip_suffix('\x07').unwrap());
                let kept = reason.filter(|_| state == ProgramState::Waiting);
                let expected = Some((state, kept, Some("a b=c".to_string())));
                assert_eq!(parse_osc_7501(&bel), expected);
                assert_eq!(parse_osc_7501(&st), expected);
            }
        }
        assert_eq!(
            format_osc_7501(ProgramState::Waiting, Some(WaitingReason::Auth), None),
            "\x1b]7501;state=waiting;reason=auth\x07"
        );
        assert_eq!(parse_osc_7501("\x1b]7501;state=working"), None);
        assert_eq!(parse_osc_7501("\x1b]7501;state=bogus\x07"), None);
    }

    #[test]
    fn osc_7501_detail_cannot_escape_or_forge_parameters() {
        let hostile = "x\x1b]0;t\x07\n;state=failed;reason=auth\x1b\\\x7f\u{9c}y";
        let seq = format_osc_7501(ProgramState::Working, None, Some(hostile));
        assert_eq!(seq.matches('\x1b').count(), 1);
        assert_eq!(seq.matches('\x07').count(), 1);
        assert_eq!(seq.matches(';').count(), 2);
        assert!(!seq.contains(['\n', '\x7f', '\u{9c}']));
        let (state, reason, detail) = parse_osc_7501(&seq).unwrap();
        assert_eq!((state, reason), (ProgramState::Working, None));
        assert_eq!(detail.unwrap(), "x]0tstate=failedreason=auth\\y");

        let long = "é".repeat(500);
        let seq = format_osc_7501(ProgramState::Failed, None, Some(&long));
        assert_eq!(parse_osc_7501(&seq).unwrap().2.unwrap().chars().count(), 120);
        assert_eq!(
            format_osc_7501(ProgramState::Failed, None, Some("\x1b;\n")),
            "\x1b]7501;state=failed\x07"
        );
    }

    #[test]
    fn osc_status_enabled_respects_override_and_rex_session() {
        for on in ["1", "true", "yes"] {
            assert!(osc_status_enabled_from(Some(on), None));
        }
        assert!(osc_status_enabled_from(None, Some("s1")));
        assert!(!osc_status_enabled_from(None, Some("")));
        assert!(!osc_status_enabled_from(None, None));
        assert!(!osc_status_enabled_from(Some("0"), Some("s1")));
    }

    #[test]
    fn status_guard_records_lifecycle_and_fails_when_dropped() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("status.jsonl");
        let sink = EventSink::open(&path).unwrap();
        let guard = ProgramStatusGuard::start("run", Some(sink.clone()));
        guard.waiting_auth("rate_limit");
        guard.working();
        guard.finish(true, None);
        drop(ProgramStatusGuard::start("run", Some(sink)));
        let states: Vec<Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["state"].clone())
            .collect();
        assert_eq!(
            states,
            ["working", "waiting", "working", "finished", "working", "failed"]
        );
    }

    #[test]
    fn auth_failures_are_distinguished_from_other_errors() {
        let denied = serde_json::json!({"api_error_status": 401});
        assert!(is_claude_auth_failure(Some(&denied), ""));
        assert!(is_auth_failure_text("provider returned HTTP 403: denied"));
        assert!(!is_auth_failure_text("max turns reached after 401 steps"));
    }
}
