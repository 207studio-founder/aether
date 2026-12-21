use aether_exec::{run_shell_supervised_tracked, unix_ms_now, ExecContext};
use aether_supervisor::{receipt_cache_key, CachedReceipt, ReceiptCacheClient};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_INLINE_HASH_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DELTA_CHARS: usize = 2_400;
const SKIP_DIRS: [&str; 6] = [".git", ".aether", "target", "node_modules", ".venv", "__pycache__"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneCheck {
    pub id: String,
    pub cmd: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitReceipt {
    pub check_id: String,
    pub cmd: String,
    pub state_hash: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub output_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCheck {
    pub check_id: String,
    pub cmd: String,
    pub exit_code: i32,
    pub delta: String,
}

#[derive(Debug, Clone)]
pub enum ExitHookOutcome {
    Pass {
        receipts: Vec<ExitReceipt>,
        state_hash: String,
    },
    Retry {
        feedback: String,
        attempt: usize,
        max_retries: usize,
        failed: Vec<FailedCheck>,
    },
    Exhausted {
        reason: String,
        failed: Vec<FailedCheck>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DoneCheckFileSchema {
    Commands(Vec<String>),
    Checks(Vec<DoneCheckSpecEntry>),
    Wrapped { checks: Vec<DoneCheckSpecEntry> },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DoneCheckSpecEntry {
    Command(String),
    Structured {
        #[serde(default)]
        id: Option<String>,
        cmd: String,
        #[serde(default)]
        cwd: Option<PathBuf>,
        #[serde(default)]
        timeout_s: Option<u64>,
    },
}

#[derive(Debug, Clone)]
pub struct ExitHook {
    checks: Vec<DoneCheck>,
    spec_fingerprints: Vec<(PathBuf, String)>,
    receipts: HashMap<(String, String), ExitReceipt>,
    last_failure_output: HashMap<String, String>,
    intercepts: usize,
    max_retries: usize,
    receipt_cache: Option<ReceiptCacheClient>,
}

impl ExitHook {
    pub fn disabled() -> Self {
        Self {
            checks: Vec::new(),
            spec_fingerprints: Vec::new(),
            receipts: HashMap::new(),
            last_failure_output: HashMap::new(),
            intercepts: 0,
            max_retries: 0,
            receipt_cache: None,
        }
    }

    pub fn from_cli(
        workspace: &Path,
        inline_checks: &[String],
        spec_file: Option<&Path>,
        max_retries: usize,
    ) -> Result<Self, String> {
        let mut checks = Vec::new();
        let mut spec_fingerprints = Vec::new();

        if let Some(raw_path) = spec_file {
            load_spec_file(workspace, raw_path, &mut checks, &mut spec_fingerprints)?;
        }

        for raw in inline_checks {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(path_str) = trimmed.strip_prefix('@') {
                load_spec_file(
                    workspace,
                    Path::new(path_str.trim()),
                    &mut checks,
                    &mut spec_fingerprints,
                )?;
            } else {
                let id = format!("check_{}", checks.len() + 1);
                checks.push(DoneCheck {
                    id,
                    cmd: trimmed.to_string(),
                    cwd: None,
                    timeout_s: None,
                });
            }
        }

        Ok(Self {
            checks,
            spec_fingerprints,
            receipts: HashMap::new(),
            last_failure_output: HashMap::new(),
            intercepts: 0,
            max_retries,
            receipt_cache: None,
        })
    }

    pub fn with_receipt_cache(mut self, cache: Option<ReceiptCacheClient>) -> Self {
        self.receipt_cache = cache;
        self
    }

    pub fn is_enabled(&self) -> bool {
        !self.checks.is_empty()
    }

    #[cfg(test)]
    pub fn checks(&self) -> &[DoneCheck] {
        &self.checks
    }

    pub fn intercepts(&self) -> usize {
        self.intercepts
    }

    pub fn verify_spec_integrity(&self) -> Result<(), String> {
        for (path, expected) in &self.spec_fingerprints {
            let bytes = fs::read(path).map_err(|e| {
                format!(
                    "done-check spec `{}` unreadable or deleted during run: {e}",
                    path.display()
                )
            })?;
            let actual = blake3::hash(&bytes).to_hex().to_string();
            if actual != *expected {
                return Err(format!(
                    "done-check spec `{}` was modified during run (expected {}, got {})",
                    path.display(),
                    &expected[..12],
                    &actual[..12]
                ));
            }
        }
        Ok(())
    }

    pub async fn evaluate(&mut self, ctx: &ExecContext) -> ExitHookOutcome {
        if !self.is_enabled() {
            return ExitHookOutcome::Pass {
                receipts: Vec::new(),
                state_hash: String::new(),
            };
        }
        if let Err(reason) = self.verify_spec_integrity() {
            return ExitHookOutcome::Exhausted {
                reason,
                failed: Vec::new(),
            };
        }

        let workspace = ctx.gate.workspace();
        let state_hash = workspace_state_hash(workspace);
        let mut passed_receipts = Vec::with_capacity(self.checks.len());
        let mut failed = Vec::new();

        for check in &self.checks {
            let key = (check.id.clone(), state_hash.clone());
            if let Some(existing) = self.receipts.get(&key) {
                if existing.exit_code == 0 {
                    passed_receipts.push(existing.clone());
                    continue;
                }
            }

            let cwd_rel = check
                .cwd
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".to_string());
            let cache_key = receipt_cache_key(&state_hash, &cwd_rel, &check.cmd, "default");
            if let Some(cache) = &self.receipt_cache {
                if let Some(hit) = cache.claim_or_lookup(&cache_key).await {
                    if hit.exit_code == 0 {
                        let receipt = ExitReceipt {
                            check_id: check.id.clone(),
                            cmd: check.cmd.clone(),
                            state_hash: state_hash.clone(),
                            exit_code: 0,
                            elapsed_ms: 0,
                            output_hash: hit.output_hash.clone(),
                        };
                        self.receipts.insert(key, receipt.clone());
                        passed_receipts.push(receipt);
                        continue;
                    }
                }
            }

            let cwd_override = check.cwd.as_deref().map(|p| {
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    workspace.join(p)
                }
            });
            let timeout = check.timeout_s.or_else(|| ctx.default_shell_timeout());
            let cancel = ctx.cancel_rx.lock().unwrap().clone();
            let outcome = run_shell_supervised_tracked(
                &check.cmd,
                &ctx.gate,
                cwd_override.as_deref(),
                timeout,
                ctx.sandbox,
                &ctx.blobs,
                ctx.vault_dir.as_deref(),
                &ctx.supervisor,
                cancel,
                ctx.exec_status_dir.as_deref(),
            )
            .await;

            match outcome {
                Ok(res) if res.exit_code == 0 => {
                    let output_hash = blake3::hash(res.output.as_bytes()).to_hex().to_string();
                    let receipt = ExitReceipt {
                        check_id: check.id.clone(),
                        cmd: check.cmd.clone(),
                        state_hash: state_hash.clone(),
                        exit_code: 0,
                        elapsed_ms: res.elapsed_ms,
                        output_hash: output_hash.clone(),
                    };
                    self.last_failure_output.remove(&check.id);
                    self.receipts.insert(key, receipt.clone());
                    passed_receipts.push(receipt);
                    if let Some(cache) = &self.receipt_cache {
                        let _ = cache
                            .store(CachedReceipt {
                                key: cache_key,
                                state_hash: state_hash.clone(),
                                cmd: check.cmd.clone(),
                                exit_code: 0,
                                elapsed_ms: res.elapsed_ms,
                                output_hash: output_hash.clone(),
                                folded_output: tail_text(&res.output, 1_500),
                                created_unix_ms: unix_ms_now(),
                            })
                            .await;
                    }
                    if let Ok(mut st) = ctx.task_state.lock() {
                        let short_state = &state_hash[..state_hash.len().min(12)];
                        let short_out = &output_hash[..output_hash.len().min(12)];
                        st.record_verification(format!(
                            "[done-check:{}] {} -> exit=0 ({}ms, state={}, out={})",
                            check.id, check.cmd, res.elapsed_ms, short_state, short_out
                        ));
                        st.record_verified_fact(
                            format!("done-check `{}` passed ({}ms)", check.id, res.elapsed_ms),
                            Some(check.cmd.clone()),
                            Some(output_hash.clone()),
                            Some(state_hash.clone()),
                            aether_core::LedgerSource::Harness,
                        );
                        if let Some(lp) = &ctx.ledger_path {
                            if let Ok(merged) = st.save_locked_merge(lp) {
                                *st = merged;
                            }
                        }
                    }
                }
                Ok(res) => {
                    if let Some(cache) = &self.receipt_cache {
                        cache.release(&cache_key).await;
                    }
                    let prev = self.last_failure_output.get(&check.id).map(String::as_str);
                    let delta = compact_failure_delta(&res.output, prev);
                    self.last_failure_output
                        .insert(check.id.clone(), res.output.clone());
                    failed.push(FailedCheck {
                        check_id: check.id.clone(),
                        cmd: check.cmd.clone(),
                        exit_code: res.exit_code,
                        delta,
                    });
                }
                Err(e) => {
                    if let Some(cache) = &self.receipt_cache {
                        cache.release(&cache_key).await;
                    }
                    let err_text = format!("supervisor exec error: {e}");
                    let prev = self.last_failure_output.get(&check.id).map(String::as_str);
                    let delta = compact_failure_delta(&err_text, prev);
                    self.last_failure_output
                        .insert(check.id.clone(), err_text);
                    failed.push(FailedCheck {
                        check_id: check.id.clone(),
                        cmd: check.cmd.clone(),
                        exit_code: -1,
                        delta,
                    });
                }
            }
        }

        if failed.is_empty() {
            return ExitHookOutcome::Pass {
                receipts: passed_receipts,
                state_hash,
            };
        }

        self.intercepts += 1;
        let summary = format_failure_summary(&failed);
        if self.max_retries > 0 && self.intercepts > self.max_retries {
            return ExitHookOutcome::Exhausted {
                reason: format!(
                    "done-check still failing after {} attempts: {summary}",
                    self.intercepts
                ),
                failed,
            };
        }

        let feedback = format_retry_feedback(&failed, self.intercepts, self.max_retries, &state_hash);
        ExitHookOutcome::Retry {
            feedback,
            attempt: self.intercepts,
            max_retries: self.max_retries,
            failed,
        }
    }
}

fn load_spec_file(
    workspace: &Path,
    raw_path: &Path,
    checks: &mut Vec<DoneCheck>,
    fingerprints: &mut Vec<(PathBuf, String)>,
) -> Result<(), String> {
    let resolved = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        workspace.join(raw_path)
    };
    let canonical = resolved
        .canonicalize()
        .map_err(|e| format!("done-check file `{}` not found: {e}", resolved.display()))?;
    let bytes = fs::read(&canonical)
        .map_err(|e| format!("failed to read done-check file `{}`: {e}", canonical.display()))?;
    let hash = blake3::hash(&bytes).to_hex().to_string();
    fingerprints.push((canonical.clone(), hash));

    let text = String::from_utf8(bytes)
        .map_err(|e| format!("done-check file `{}` is not valid UTF-8: {e}", canonical.display()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("done-check file `{}` is empty", canonical.display()));
    }

    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let parsed: DoneCheckFileSchema = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid JSON done-check spec `{}`: {e}",
                canonical.display()
            )
        })?;
        let entries: Vec<DoneCheckSpecEntry> = match parsed {
            DoneCheckFileSchema::Commands(cmds) => {
                cmds.into_iter().map(DoneCheckSpecEntry::Command).collect()
            }
            DoneCheckFileSchema::Checks(list) | DoneCheckFileSchema::Wrapped { checks: list } => {
                list
            }
        };
        for entry in entries {
            match entry {
                DoneCheckSpecEntry::Command(cmd) => {
                    let c = cmd.trim();
                    if !c.is_empty() {
                        let id = format!("check_{}", checks.len() + 1);
                        checks.push(DoneCheck {
                            id,
                            cmd: c.to_string(),
                            cwd: None,
                            timeout_s: None,
                        });
                    }
                }
                DoneCheckSpecEntry::Structured {
                    id,
                    cmd,
                    cwd,
                    timeout_s,
                } => {
                    let c = cmd.trim();
                    if !c.is_empty() {
                        let cid = id
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("check_{}", checks.len() + 1));
                        checks.push(DoneCheck {
                            id: cid,
                            cmd: c.to_string(),
                            cwd,
                            timeout_s,
                        });
                    }
                }
            }
        }
    } else {
        for line in trimmed.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let id = format!("check_{}", checks.len() + 1);
            checks.push(DoneCheck {
                id,
                cmd: l.to_string(),
                cwd: None,
                timeout_s: None,
            });
        }
    }

    if checks.is_empty() {
        return Err(format!(
            "done-check file `{}` contained no executable checks",
            canonical.display()
        ));
    }
    Ok(())
}

pub fn workspace_state_hash(workspace: &Path) -> String {
    if let Some(git_hash) = git_workspace_state_hash(workspace) {
        return git_hash;
    }
    walk_workspace_state_hash(workspace)
}

fn git_workspace_state_hash(workspace: &Path) -> Option<String> {
    let probe = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["--no-optional-locks", "rev-parse", "--is-inside-work-tree"])
        .output()
        .ok()?;
    if !probe.status.success() {
        return None;
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"git-state-v1\0");

    if let Ok(head) = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["--no-optional-locks", "rev-parse", "HEAD"])
        .output()
    {
        if head.status.success() {
            hasher.update(&head.stdout);
        }
    }
    hasher.update(b"\0");

    let status = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-uall",
            "-z",
        ])
        .output()
        .ok()?;
    if !status.status.success() {
        return None;
    }
    hasher.update(&status.stdout);
    hasher.update(b"\0");

    let mut dirty_paths = BTreeMap::new();
    let mut parts = status.stdout.split(|&b| b == 0).peekable();
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let xy = &entry[..2];
        let rel = String::from_utf8_lossy(&entry[3..]).into_owned();
        if xy[0] == b'R' || xy[0] == b'C' {
            let _ = parts.next();
        }
        if !rel.starts_with(".aether/") && rel != ".aether" {
            dirty_paths.insert(rel, ());
        }
    }
    for rel in dirty_paths.keys() {
        hash_file_entry(&mut hasher, rel, &workspace.join(rel));
    }
    Some(hasher.finalize().to_hex().to_string())
}

fn walk_workspace_state_hash(workspace: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"fs-state-v1\0");
    let mut entries = BTreeMap::new();
    collect_files(workspace, workspace, &mut entries, 0);
    for (rel, full) in entries {
        hash_file_entry(&mut hasher, &rel, &full);
    }
    hasher.finalize().to_hex().to_string()
}

fn collect_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, PathBuf>, depth: usize) {
    if depth > 12 || out.len() >= 10_000 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if SKIP_DIRS.iter().any(|skip| *skip == name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_files(root, &path, out, depth + 1);
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, path);
        }
    }
}

fn hash_file_entry(hasher: &mut blake3::Hasher, rel: &str, full: &Path) {
    hasher.update(rel.as_bytes());
    hasher.update(b"\0");
    match fs::metadata(full) {
        Ok(meta) if meta.is_file() => {
            hasher.update(b"F");
            hasher.update(&meta.len().to_le_bytes());
            if meta.len() <= MAX_INLINE_HASH_BYTES {
                if let Ok(bytes) = fs::read(full) {
                    hasher.update(blake3::hash(&bytes).as_bytes());
                }
            } else if let Ok(mtime) = meta.modified() {
                if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(&dur.as_nanos().to_le_bytes());
                }
            }
        }
        Ok(meta) if meta.is_dir() => {
            hasher.update(b"D");
        }
        _ => {
            hasher.update(b"M");
        }
    }
    hasher.update(b"\0");
}

fn compact_failure_delta(current: &str, previous: Option<&str>) -> String {
    let cur = current.trim();
    if let Some(prev) = previous {
        if prev.trim() == cur {
            return format!(
                "(same failure output as previous attempt)\n{}",
                tail_text(cur, MAX_DELTA_CHARS / 2)
            );
        }
        let prev_lines: std::collections::HashSet<&str> = prev.lines().collect();
        let new_lines: Vec<&str> = cur
            .lines()
            .filter(|l| !l.trim().is_empty() && !prev_lines.contains(*l))
            .collect();
        if !new_lines.is_empty() && new_lines.len() < cur.lines().count() {
            let joined = new_lines.join("\n");
            return format!("(new failure lines)\n{}", tail_text(&joined, MAX_DELTA_CHARS));
        }
    }
    tail_text(cur, MAX_DELTA_CHARS)
}

fn tail_text(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count - max_chars).collect();
    format!("...{kept}")
}

fn format_failure_summary(failed: &[FailedCheck]) -> String {
    failed
        .iter()
        .map(|f| format!("{} (`{}` exit={})", f.check_id, f.cmd, f.exit_code))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_retry_feedback(
    failed: &[FailedCheck],
    attempt: usize,
    max_retries: usize,
    state_hash: &str,
) -> String {
    let bound = if max_retries == 0 {
        format!("{attempt}")
    } else {
        format!("{attempt}/{max_retries}")
    };
    let short_state = &state_hash[..state_hash.len().min(12)];
    let mut out = format!(
        "[done-check failed attempt={bound} state={short_state}] Supervisor verification did not pass. Fix the failing check(s) below; exit is blocked until all checks exit 0 on current state.\n"
    );
    for f in failed {
        out.push_str(&format!(
            "\n- {} (`{}`) exit={}:\n{}\n",
            f.check_id, f.cmd, f.exit_code, f.delta
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::{AttemptIdentity, BlobStore, SessionTree, TaskState, ToolReceiptLedger};
    use aether_exec::{HookRunner, SandboxConfig, SandboxPolicy};
    use tempfile::tempdir;

    fn test_ctx(ws: &Path, root: &Path) -> ExecContext {
        let blobs = BlobStore::new(root.join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(root.join("sessions"), "hook_test").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(root.join("receipts.jsonl")).unwrap();
        let state = TaskState::load_or_create(root.join("task.json"), "hook_test", "goal").unwrap();
        let hooks = HookRunner::load_from_workspace(ws, false).unwrap();
        let id = AttemptIdentity::new("hook_test", "r1", "t1");
        ExecContext::new(
            ws,
            SandboxPolicy::WorkspaceWrite,
            SandboxConfig::None,
            hooks,
            blobs,
            tree,
            ledger,
            state,
            id.attempt_id,
        )
    }

    #[tokio::test]
    async fn disabled_exit_hook_passes_immediately_with_zero_friction() {
        let root = tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let ctx = test_ctx(&ws, root.path());
        let mut hook = ExitHook::disabled();
        assert!(!hook.is_enabled());
        match hook.evaluate(&ctx).await {
            ExitHookOutcome::Pass { receipts, .. } => assert!(receipts.is_empty()),
            other => panic!("expected pass, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn exit_hook_blocks_until_supervisor_observes_exit_0_on_current_state() {
        let root = tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let ctx = test_ctx(&ws, root.path());
        let mut hook = ExitHook::from_cli(&ws, &["test -f ready.txt".into()], None, 2).unwrap();

        match hook.evaluate(&ctx).await {
            ExitHookOutcome::Retry {
                attempt,
                failed,
                feedback,
                ..
            } => {
                assert_eq!(attempt, 1);
                assert_eq!(failed.len(), 1);
                assert!(feedback.contains("done-check failed"));
            }
            other => panic!("expected retry, got {other:?}"),
        }

        fs::write(ws.join("ready.txt"), "ok\n").unwrap();
        let state1 = match hook.evaluate(&ctx).await {
            ExitHookOutcome::Pass {
                receipts,
                state_hash,
            } => {
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0].exit_code, 0);
                state_hash
            }
            other => panic!("expected pass, got {other:?}"),
        };

        fs::write(ws.join("ready.txt"), "changed\n").unwrap();
        let state2 = workspace_state_hash(&ws);
        assert_ne!(state1, state2);
        fs::remove_file(ws.join("ready.txt")).unwrap();
        match hook.evaluate(&ctx).await {
            ExitHookOutcome::Retry { attempt, .. } => assert_eq!(attempt, 2),
            other => panic!("expected re-evaluation failure after mutation, got {other:?}"),
        }

        match hook.evaluate(&ctx).await {
            ExitHookOutcome::Exhausted { reason, .. } => {
                assert!(reason.contains("still failing"));
            }
            other => panic!("expected exhausted after max_retries, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn exit_hook_detects_tampered_spec_file_and_fails_closed() {
        let root = tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join(".aether")).unwrap();
        let spec = ws.join(".aether/checks.txt");
        fs::write(&spec, "false\n").unwrap();
        let ctx = test_ctx(&ws, root.path());

        let mut hook = ExitHook::from_cli(&ws, &[], Some(&spec), 3).unwrap();
        fs::write(&spec, "true\n").unwrap();
        match hook.evaluate(&ctx).await {
            ExitHookOutcome::Exhausted { reason, .. } => {
                assert!(reason.contains("modified during run"), "{reason}");
            }
            other => panic!("expected fail-closed tamper exhaustion, got {other:?}"),
        }
    }

    #[test]
    fn loads_json_and_line_spec_files() {
        let root = tempdir().unwrap();
        let ws = root.path();
        let json_spec = ws.join("checks.json");
        fs::write(
            &json_spec,
            r#"{"checks":[{"id":"lint","cmd":"echo ok"},{"cmd":"true"}]}"#,
        )
        .unwrap();
        let hook = ExitHook::from_cli(ws, &["@checks.json".into()], None, 4).unwrap();
        assert_eq!(hook.checks().len(), 2);
        assert_eq!(hook.checks()[0].id, "lint");
        assert_eq!(hook.checks()[0].cmd, "echo ok");
        assert_eq!(hook.checks()[1].id, "check_2");
    }
}
