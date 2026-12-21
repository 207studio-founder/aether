use crate::shell::{native_path_string, AETHER_JOB_DIR_ENV, AETHER_LEDGER_PATH_ENV};
use crate::status::unix_ms_now;
use aether_policy::{SandboxConfig, SandboxPolicy};
use serde::{Deserialize, Serialize};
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

pub fn spec_path(job_dir: &Path, job_id: &str) -> PathBuf {
    job_dir.join(format!("{job_id}.spec.json"))
}

fn record_path(job_dir: &Path, job_id: &str) -> PathBuf {
    job_dir.join(format!("{job_id}.json"))
}

pub fn log_path(job_dir: &Path, job_id: &str) -> PathBuf {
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

pub fn save_job_record(job_dir: &Path, job_id: &str, record: &AsyncJobRecord) -> Result<(), String> {
    validate_job_id(job_id)?;
    atomic_write_json(&record_path(job_dir, job_id), record)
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
    save_job_record(job_dir, &spec.id, &initial)?;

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
    let _ = save_job_record(job_dir, &spec.id, &initial);
    Ok(initial)
}

pub fn load_job_raw(job_dir: &Path, job_id: &str) -> Result<AsyncJobRecord, String> {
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
                    let _ = save_job_record(job_dir, job_id, &rec);
                } else {
                    rec = recheck;
                }
            }
        }
    }
    Ok(rec)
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
