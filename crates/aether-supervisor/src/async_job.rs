use aether_core::{BlobStore, LedgerSource, TaskState};
use aether_exec::job_client::{load_job_raw, log_path, save_job_record, spec_path};
use aether_exec::shell::native_path_string;
use aether_exec::{
    compact_shell_output, load_job, unix_ms_now, validate_job_id, AsyncJobRecord, AsyncJobSpec,
    AsyncJobState, AETHER_JOB_DIR_ENV, AETHER_LEDGER_PATH_ENV,
};
use aether_policy::PolicyGate;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
    let _ = save_job_record(job_dir, job_id, &rec);

    let gate = PolicyGate::new(&spec.workspace, spec.sandbox_policy);
    if let Err(e) = gate.check_shell(&spec.cmd) {
        rec.state = AsyncJobState::Failed;
        rec.exit_code = Some(126);
        rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        rec.finished_unix_ms = Some(unix_ms_now());
        rec.folded_summary = format!("policy denied: {e}");
        let _ = save_job_record(job_dir, job_id, &rec);
        return 126;
    }

    let log_file = match OpenOptions::new().create(true).write(true).truncate(true).open(&lp) {
        Ok(f) => f,
        Err(e) => {
            rec.state = AsyncJobState::Failed;
            rec.exit_code = Some(1);
            rec.finished_unix_ms = Some(unix_ms_now());
            rec.folded_summary = format!("failed to open job log: {e}");
            let _ = save_job_record(job_dir, job_id, &rec);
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
    #[cfg(windows)]
    if let Ok(path_val) = std::env::var("PATH") {
        child_cmd.env("PATH", aether_exec::demote_windows_apps_path_entries(&path_val, ';'));
    }

    #[cfg(windows)]
    let (mut child, job) = match aether_exec::wrap_std_child_in_kill_on_close_job(&mut child_cmd, 0) {
        Ok(pair) => pair,
        Err(e) => {
            rec.state = AsyncJobState::Failed;
            rec.exit_code = Some(127);
            rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            rec.finished_unix_ms = Some(unix_ms_now());
            rec.folded_summary = format!("spawn failed: {e}");
            let _ = save_job_record(job_dir, job_id, &rec);
            return 127;
        }
    };
    #[cfg(not(windows))]
    let mut child = match child_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            rec.state = AsyncJobState::Failed;
            rec.exit_code = Some(127);
            rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            rec.finished_unix_ms = Some(unix_ms_now());
            rec.folded_summary = format!("spawn failed: {e}");
            let _ = save_job_record(job_dir, job_id, &rec);
            return 127;
        }
    };

    let timeout = spec.timeout_s.filter(|&s| s > 0).map(Duration::from_secs);
    let mut timed_out = false;
    #[cfg(windows)]
    let mut last_track = Instant::now();
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                #[cfg(windows)]
                if last_track.elapsed() >= Duration::from_millis(250) {
                    let _ = job.refresh_tracked_processes();
                    last_track = Instant::now();
                }
                if let Some(limit) = timeout {
                    if started.elapsed() >= limit {
                        timed_out = true;
                        #[cfg(windows)]
                        {
                            let _ = job.terminate_all(124);
                        }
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
    #[cfg(windows)]
    {
        let _ = job.terminate_all(1);
    }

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
    let _ = save_job_record(job_dir, job_id, &rec);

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
        save_job_record(job_dir, job_id, &rec)?;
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
    use aether_exec::new_job_id;
    use aether_policy::{SandboxConfig, SandboxPolicy};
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
        fs::write(spec_path(&jobs, &id), serde_json::to_vec_pretty(&spec).unwrap()).unwrap();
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
