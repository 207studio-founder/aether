use crate::compact::compact_shell_output;
use crate::policy::{PolicyGate, SandboxPolicy};
use crate::sandbox::SandboxConfig;
use crate::shell::{native_path_string, AETHER_JOB_DIR_ENV, AETHER_LEDGER_PATH_ENV};
use crate::status::unix_ms_now;
use aether_core::{BlobStore, LedgerSource, TaskState};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const BG_RUNNER_SUBCOMMAND: &str = "__aether_bg_runner";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncJobState {
    Running,
    Done,
    Failed,
    Killed,
}

impl AsyncJobState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsyncJobSpec {
    pub id: String,
    pub cmd: String,
    pub cwd: PathBuf,
    pub workspace: PathBuf,
    pub sandbox_policy: SandboxPolicy,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub timeout_s: Option<u64>,
    #[serde(default)]
    pub ledger_path: Option<PathBuf>,
    #[serde(default)]
    pub blobs_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsyncJobRecord {
    pub id: String,
    pub cmd: String,
    pub cwd: PathBuf,
    pub state: AsyncJobState,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub pgid: Option<i32>,
    pub started_unix_ms: u64,
    #[serde(default)]
    pub finished_unix_ms: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    pub log_path: PathBuf,
    #[serde(default)]
    pub folded_summary: String,
    #[serde(default)]
    pub output_hash: Option<String>,
}

pub fn new_job_id() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("j-{}", &raw[..8])
}

pub fn validate_job_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(format!("invalid job id `{id}`"));
    }
    Ok(())
}

fn spec_path(job_dir: &Path, job_id: &str) -> PathBuf {
    job_dir.join(format!("{job_id}.spec.json"))
}

fn record_path(job_dir: &Path, job_id: &str) -> PathBuf {
    job_dir.join(format!("{job_id}.json"))
}

fn log_path(job_dir: &Path, job_id: &str) -> PathBuf {
    job_dir.join(format!("{job_id}.log"))
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-job-{}", Uuid::new_v4()));
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&bytes).map_err(|e| e.to_string())?;
        let _ = f.sync_all();
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

pub fn start_detached_job(
    job_dir: &Path,
    spec: AsyncJobSpec,
    runner_exe: &Path,
) -> Result<AsyncJobRecord, String> {
    validate_job_id(&spec.id)?;
    fs::create_dir_all(job_dir).map_err(|e| format!("create job dir: {e}"))?;
    let log = log_path(job_dir, &spec.id);
    let _ = OpenOptions::new().create(true).append(true).open(&log);

    atomic_write_json(&spec_path(job_dir, &spec.id), &spec)?;

    let mut initial = AsyncJobRecord {
        id: spec.id.clone(),
        cmd: spec.cmd.clone(),
        cwd: spec.cwd.clone(),
        state: AsyncJobState::Running,
        pid: None,
        pgid: None,
        started_unix_ms: unix_ms_now(),
        finished_unix_ms: None,
        exit_code: None,
        elapsed_ms: None,
        log_path: log,
        folded_summary: String::new(),
        output_hash: None,
    };
    atomic_write_json(&record_path(job_dir, &spec.id), &initial)?;

    let mut cmd = Command::new(runner_exe);
    cmd.arg(BG_RUNNER_SUBCOMMAND)
        .arg(job_dir)
        .arg(&spec.id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env(AETHER_JOB_DIR_ENV, native_path_string(job_dir))
        .env("AETHER_WORKSPACE", native_path_string(&spec.workspace));
    if let Some(lp) = &spec.ledger_path {
        cmd.env(AETHER_LEDGER_PATH_ENV, native_path_string(lp));
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn detached job runner: {e}"))?;
    let pid = child.id();
    initial.pid = Some(pid);
    #[cfg(unix)]
    {
        initial.pgid = Some(pid as i32);
    }
    if let Ok(existing) = load_job_raw(job_dir, &spec.id) {
        if existing.state.is_terminal() {
            return Ok(existing);
        }
    }
    let _ = atomic_write_json(&record_path(job_dir, &spec.id), &initial);
    Ok(initial)
}

pub fn run_bg_runner_main(job_dir: &Path, job_id: &str) -> i32 {
    if validate_job_id(job_id).is_err() {
        return 2;
    }
    let sp = spec_path(job_dir, job_id);
    let raw = match fs::read_to_string(&sp) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let spec: AsyncJobSpec = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    let rp = record_path(job_dir, job_id);
    let lp = log_path(job_dir, job_id);
    let started = Instant::now();
    let started_ms = unix_ms_now();
    let runner_pid = std::process::id();

    let mut rec = AsyncJobRecord {
        id: spec.id.clone(),
        cmd: spec.cmd.clone(),
        cwd: spec.cwd.clone(),
        state: AsyncJobState::Running,
        pid: Some(runner_pid),
        pgid: {
            #[cfg(unix)]
            {
                Some(runner_pid as i32)
            }
            #[cfg(not(unix))]
            {
                None
            }
        },
        started_unix_ms: started_ms,
        finished_unix_ms: None,
        exit_code: None,
        elapsed_ms: None,
        log_path: lp.clone(),
        folded_summary: String::new(),
        output_hash: None,
    };
    let _ = atomic_write_json(&rp, &rec);

    let gate = PolicyGate::new(&spec.workspace, spec.sandbox_policy);
    if let Err(e) = gate.check_shell(&spec.cmd) {
        rec.state = AsyncJobState::Failed;
        rec.exit_code = Some(126);
        rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        rec.finished_unix_ms = Some(unix_ms_now());
        rec.folded_summary = format!("policy denied: {e}");
        let _ = atomic_write_json(&rp, &rec);
        return 126;
    }

    let log_file = match OpenOptions::new().create(true).write(true).truncate(true).open(&lp) {
        Ok(f) => f,
        Err(e) => {
            rec.state = AsyncJobState::Failed;
            rec.exit_code = Some(1);
            rec.finished_unix_ms = Some(unix_ms_now());
            rec.folded_summary = format!("failed to open job log: {e}");
            let _ = atomic_write_json(&rp, &rec);
            return 1;
        }
    };
    let err_file = match log_file.try_clone() {
        Ok(f) => f,
        Err(_) => return 1,
    };

    let mut child_cmd = {
        #[cfg(unix)]
        {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(&spec.cmd);
            c
        }
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", &spec.cmd]);
            c
        }
    };
    child_cmd
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file))
        .env("AETHER_WORKSPACE", native_path_string(&spec.workspace))
        .env(AETHER_JOB_DIR_ENV, native_path_string(job_dir));
    if let Some(ledger_p) = &spec.ledger_path {
        child_cmd.env(AETHER_LEDGER_PATH_ENV, native_path_string(ledger_p));
    }

    let mut child = match child_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            rec.state = AsyncJobState::Failed;
            rec.exit_code = Some(127);
            rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            rec.finished_unix_ms = Some(unix_ms_now());
            rec.folded_summary = format!("spawn failed: {e}");
            let _ = atomic_write_json(&rp, &rec);
            return 127;
        }
    };

    let timeout = spec.timeout_s.filter(|&s| s > 0).map(Duration::from_secs);
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if let Some(limit) = timeout {
                    if started.elapsed() >= limit {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break 124;
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => break -1,
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let raw_bytes = fs::read(&lp).unwrap_or_default();
    let output_hash = blake3::hash(&raw_bytes).to_hex().to_string();
    let raw_text = String::from_utf8_lossy(&raw_bytes);
    let blobs = spec
        .blobs_dir
        .as_deref()
        .and_then(|d| BlobStore::new(d).ok())
        .or_else(|| BlobStore::new(job_dir.join("blobs")).ok());
    let folded = if let Some(ref store) = blobs {
        compact_shell_output(&spec.cmd, &raw_bytes, exit_code, store)
    } else {
        tail_chars(&raw_text, 4_000)
    };
    let summary = if timed_out {
        format!("[timed out after {}s]\n{folded}", spec.timeout_s.unwrap_or(0))
    } else {
        folded
    };

    if let Ok(cur) = load_job_raw(job_dir, job_id) {
        if cur.state == AsyncJobState::Killed {
            return 137;
        }
    }

    rec.state = if exit_code == 0 {
        AsyncJobState::Done
    } else {
        AsyncJobState::Failed
    };
    rec.exit_code = Some(exit_code);
    rec.elapsed_ms = Some(elapsed_ms);
    rec.finished_unix_ms = Some(unix_ms_now());
    rec.folded_summary = summary;
    rec.output_hash = Some(output_hash.clone());
    let _ = atomic_write_json(&rp, &rec);

    if let Some(ledger_p) = &spec.ledger_path {
        if let Ok(mut st) = TaskState::load_or_create(ledger_p, "async-job", "") {
            let short_cmd: String = spec
                .cmd
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            if exit_code == 0 {
                st.record_verified_fact(
                    format!("bg job {} (`{short_cmd}`) -> exit=0 ({elapsed_ms}ms)", spec.id),
                    Some(short_cmd),
                    Some(output_hash),
                    None,
                    LedgerSource::Harness,
                );
            } else {
                st.record_dead_end(
                    short_cmd,
                    Some(format!("bg job {} exit={exit_code}", spec.id)),
                    Some(output_hash),
                    LedgerSource::Harness,
                );
            }
            let _ = st.save_locked_merge(ledger_p);
        }
    }

    if exit_code == 0 {
        0
    } else {
        1
    }
}

fn load_job_raw(job_dir: &Path, job_id: &str) -> Result<AsyncJobRecord, String> {
    validate_job_id(job_id)?;
    let raw = fs::read_to_string(record_path(job_dir, job_id))
        .map_err(|e| format!("job `{job_id}` not found: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("corrupt job record `{job_id}`: {e}"))
}

pub fn load_job(job_dir: &Path, job_id: &str) -> Result<AsyncJobRecord, String> {
    let mut rec = load_job_raw(job_dir, job_id)?;
    if rec.state == AsyncJobState::Running {
        if let Some(pid) = rec.pid {
            if !process_is_alive(pid) {
                let recheck = load_job_raw(job_dir, job_id).unwrap_or(rec.clone());
                if recheck.state == AsyncJobState::Running {
                    rec.state = AsyncJobState::Failed;
                    rec.exit_code = Some(-1);
                    rec.finished_unix_ms = Some(unix_ms_now());
                    rec.elapsed_ms =
                        Some(unix_ms_now().saturating_sub(rec.started_unix_ms));
                    if rec.folded_summary.is_empty() {
                        rec.folded_summary = tail_job_log(job_dir, job_id, 40).unwrap_or_default();
                    }
                    let _ = atomic_write_json(&record_path(job_dir, job_id), &rec);
                } else {
                    rec = recheck;
                }
            }
        }
    }
    Ok(rec)
}

pub fn list_jobs(job_dir: &Path) -> Vec<AsyncJobRecord> {
    let Ok(rd) = fs::read_dir(job_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if let Some(stem) = s.strip_suffix(".json") {
            if stem.ends_with(".spec") {
                continue;
            }
            if let Ok(rec) = load_job(job_dir, stem) {
                out.push(rec);
            }
        }
    }
    out.sort_by_key(|r| r.started_unix_ms);
    out
}

pub async fn wait_job(
    job_dir: &Path,
    job_id: &str,
    timeout: Option<Duration>,
) -> Result<AsyncJobRecord, String> {
    let started = Instant::now();
    loop {
        let rec = load_job(job_dir, job_id)?;
        if rec.state.is_terminal() {
            return Ok(rec);
        }
        if let Some(limit) = timeout {
            if started.elapsed() >= limit {
                return Ok(rec);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub fn tail_job_log(job_dir: &Path, job_id: &str, max_lines: usize) -> Result<String, String> {
    validate_job_id(job_id)?;
    let path = log_path(job_dir, job_id);
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read log for `{job_id}`: {e}"))?;
    let lines: Vec<&str> = raw.lines().collect();
    let keep = max_lines.max(1);
    let start = lines.len().saturating_sub(keep);
    Ok(lines[start..].join("\n"))
}

pub fn kill_job(job_dir: &Path, job_id: &str) -> Result<AsyncJobRecord, String> {
    let mut rec = load_job(job_dir, job_id)?;
    if !rec.state.is_terminal() {
        #[cfg(unix)]
        {
            if let Some(pgid) = rec.pgid.filter(|&p| p > 1) {
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGTERM);
                }
                std::thread::sleep(Duration::from_millis(120));
                unsafe {
                    let _ = libc::kill(-pgid, libc::SIGKILL);
                }
            } else if let Some(pid) = rec.pid {
                unsafe {
                    let _ = libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        {
            if let Some(pid) = rec.pid {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .status();
            }
        }
        rec.state = AsyncJobState::Killed;
        rec.exit_code = Some(137);
        rec.finished_unix_ms = Some(unix_ms_now());
        rec.elapsed_ms = Some(unix_ms_now().saturating_sub(rec.started_unix_ms));
        atomic_write_json(&record_path(job_dir, job_id), &rec)?;
    }
    Ok(rec)
}

pub fn collect_newly_completed_jobs(
    job_dir: &Path,
    seen: &mut HashSet<String>,
) -> Vec<AsyncJobRecord> {
    let mut ready = Vec::new();
    for rec in list_jobs(job_dir) {
        if rec.state.is_terminal() && seen.insert(rec.id.clone()) {
            ready.push(rec);
        }
    }
    ready
}

pub fn format_job_ticket(rec: &AsyncJobRecord, elapsed_s: u64) -> String {
    let preview: String = rec.cmd.lines().next().unwrap_or("").chars().take(100).collect();
    format!(
        "[async job={} state={} elapsed={}s cmd=`{}`]\nInspect/await with: bg status {} | bg wait {} | bg tail {} | bg kill {}",
        rec.id,
        rec.state.as_str(),
        elapsed_s,
        preview,
        rec.id,
        rec.id,
        rec.id,
        rec.id
    )
}

pub fn format_job_completion(rec: &AsyncJobRecord) -> String {
    let exit = rec.exit_code.unwrap_or(-1);
    let ms = rec.elapsed_ms.unwrap_or(0);
    let mut out = format!(
        "[async job={} state={} exit={} {}ms log={}]",
        rec.id,
        rec.state.as_str(),
        exit,
        ms,
        rec.log_path.display()
    );
    if !rec.folded_summary.trim().is_empty() {
        out.push('\n');
        out.push_str(rec.folded_summary.trim_end());
    }
    out
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let res = unsafe { libc::kill(pid as i32, 0) };
        if res == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count - max_chars).collect();
    format!("...{kept}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn job_id_validation_rejects_traversal() {
        assert!(validate_job_id("j-1234abcd").is_ok());
        assert!(validate_job_id("../escape").is_err());
        assert!(validate_job_id("").is_err());
    }

    #[test]
    fn bg_runner_executes_folds_and_updates_ledger() {
        let root = tempdir().unwrap();
        let ws = root.path().join("ws");
        let jobs = root.path().join("jobs");
        let ledger = root.path().join("ledger.json");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&jobs).unwrap();

        let id = new_job_id();
        let spec = AsyncJobSpec {
            id: id.clone(),
            cmd: "printf 'ASYNC_RUNNER_OK\\n'".into(),
            cwd: ws.clone(),
            workspace: ws,
            sandbox_policy: SandboxPolicy::WorkspaceWrite,
            sandbox: SandboxConfig::None,
            timeout_s: Some(10),
            ledger_path: Some(ledger.clone()),
            blobs_dir: None,
        };
        atomic_write_json(&spec_path(&jobs, &id), &spec).unwrap();
        let code = run_bg_runner_main(&jobs, &id);
        assert_eq!(code, 0);

        let rec = load_job(&jobs, &id).unwrap();
        assert_eq!(rec.state, AsyncJobState::Done);
        assert_eq!(rec.exit_code, Some(0));
        assert!(rec.folded_summary.contains("ASYNC_RUNNER_OK"));
        assert!(rec.output_hash.is_some());

        let saved_ledger = TaskState::load(&ledger).unwrap();
        assert_eq!(saved_ledger.verified_facts.len(), 1);
    }
}
