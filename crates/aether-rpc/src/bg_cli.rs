use crate::config::AppPaths;
use aether_exec::{
    format_job_completion, format_job_ticket, load_job, new_job_id, start_detached_job,
    tail_job_log, wait_job, AsyncJobSpec, SandboxConfig, SandboxPolicy, AETHER_JOB_DIR_ENV,
    AETHER_LEDGER_PATH_ENV,
};
use aether_supervisor::{kill_job, list_jobs};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const USAGE: &str = "\
Usage: bg [--job-dir DIR] <subcommand> ...
  bg start [--timeout SECS] [--cwd DIR] <cmd...>
  bg status [job-id]
  bg wait <job-id> [--timeout SECS]
  bg tail <job-id> [lines]
  bg kill <job-id>
  bg list";

pub fn is_bg_shim_name(arg0: &OsStr) -> bool {
    Path::new(arg0)
        .file_stem()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("bg"))
}

pub fn run_bg_cli_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("bg tokio runtime");
    match rt.block_on(run_bg_cli(&args, None)) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{out}");
            }
            0
        }
        Err(e) => {
            eprintln!("bg: {e}");
            1
        }
    }
}

pub async fn run_bg_cli(args: &[String], explicit_dir: Option<&Path>) -> Result<String, String> {
    let mut dir_override = explicit_dir.map(Path::to_path_buf);
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--job-dir" {
            let Some(v) = args.get(i + 1) else {
                return Err("missing value for --job-dir".to_string());
            };
            dir_override = Some(PathBuf::from(v));
            i += 2;
            continue;
        }
        rest.push(args[i].clone());
        i += 1;
    }

    let Some(sub) = rest.first().map(String::as_str) else {
        return Ok(USAGE.to_string());
    };
    if matches!(sub, "-h" | "--help" | "help") {
        return Ok(USAGE.to_string());
    }

    let job_dir = resolve_job_dir(dir_override.as_deref())?;
    let tail = &rest[1..];

    match sub {
        "start" => {
            let mut timeout_s: Option<u64> = None;
            let mut cwd_opt: Option<PathBuf> = None;
            let mut cmd_parts = Vec::new();
            let mut idx = 0;
            while idx < tail.len() {
                match tail[idx].as_str() {
                    "--timeout" => {
                        let v = tail
                            .get(idx + 1)
                            .ok_or_else(|| "missing value for --timeout".to_string())?;
                        timeout_s = Some(
                            v.parse::<u64>()
                                .map_err(|_| format!("invalid --timeout `{v}`"))?,
                        );
                        idx += 2;
                    }
                    "--cwd" => {
                        let v = tail
                            .get(idx + 1)
                            .ok_or_else(|| "missing value for --cwd".to_string())?;
                        cwd_opt = Some(PathBuf::from(v));
                        idx += 2;
                    }
                    "--" => {
                        cmd_parts.extend(tail[idx + 1..].iter().cloned());
                        break;
                    }
                    other => {
                        cmd_parts.push(other.to_string());
                        idx += 1;
                    }
                }
            }
            let cmd = cmd_parts.join(" ").trim().to_string();
            if cmd.is_empty() {
                return Err("usage: bg start [--timeout SECS] [--cwd DIR] <cmd...>".to_string());
            }
            let workspace = std::env::var_os("AETHER_WORKSPACE")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let cwd = cwd_opt.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| workspace.clone())
            });
            let policy = match std::env::var("AETHER_SANDBOX_POLICY").ok().as_deref() {
                Some("read_only") => SandboxPolicy::ReadOnly,
                Some("full_access") => SandboxPolicy::FullAccess,
                _ => SandboxPolicy::WorkspaceWrite,
            };
            let ledger_path = std::env::var_os(AETHER_LEDGER_PATH_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let spec = AsyncJobSpec {
                id: new_job_id(),
                cmd,
                cwd,
                workspace,
                sandbox_policy: policy,
                sandbox: SandboxConfig::None,
                timeout_s,
                ledger_path,
                blobs_dir: None,
            };
            let rec = start_detached_job(&job_dir, spec, &exe)?;
            Ok(format_job_ticket(&rec, 0))
        }
        "list" => {
            let jobs = list_jobs(&job_dir);
            if jobs.is_empty() {
                return Ok("(no background jobs)".to_string());
            }
            let lines: Vec<String> = jobs
                .into_iter()
                .map(|j| {
                    let exit = j
                        .exit_code
                        .map(|c| format!(" exit={c}"))
                        .unwrap_or_default();
                    let cmd: String = j.cmd.lines().next().unwrap_or("").chars().take(72).collect();
                    format!("{}  {:7}{}  {}", j.id, j.state.as_str(), exit, cmd)
                })
                .collect();
            Ok(lines.join("\n"))
        }
        "status" => {
            if let Some(id) = tail.first() {
                let rec = load_job(&job_dir, id)?;
                if rec.state.is_terminal() {
                    Ok(format_job_completion(&rec))
                } else {
                    let elapsed_s = aether_exec::unix_ms_now()
                        .saturating_sub(rec.started_unix_ms)
                        / 1000;
                    Ok(format_job_ticket(&rec, elapsed_s))
                }
            } else {
                let jobs = list_jobs(&job_dir);
                if jobs.is_empty() {
                    return Ok("(no background jobs)".to_string());
                }
                let lines: Vec<String> = jobs
                    .into_iter()
                    .map(|j| format!("{} state={}", j.id, j.state.as_str()))
                    .collect();
                Ok(lines.join("\n"))
            }
        }
        "wait" => {
            let Some(id) = tail.first() else {
                return Err("usage: bg wait <job-id> [--timeout SECS]".to_string());
            };
            let mut timeout = Some(Duration::from_secs(300));
            let mut idx = 1;
            while idx < tail.len() {
                if tail[idx] == "--timeout" {
                    let v = tail
                        .get(idx + 1)
                        .ok_or_else(|| "missing value for --timeout".to_string())?;
                    let secs = v
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --timeout `{v}`"))?;
                    timeout = (secs > 0).then(|| Duration::from_secs(secs));
                    idx += 2;
                    continue;
                }
                idx += 1;
            }
            let rec = wait_job(&job_dir, id, timeout).await?;
            if rec.state.is_terminal() {
                Ok(format_job_completion(&rec))
            } else {
                let elapsed_s = aether_exec::unix_ms_now()
                    .saturating_sub(rec.started_unix_ms)
                    / 1000;
                Ok(format_job_ticket(&rec, elapsed_s))
            }
        }
        "tail" => {
            let Some(id) = tail.first() else {
                return Err("usage: bg tail <job-id> [lines]".to_string());
            };
            let n = tail
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(40);
            tail_job_log(&job_dir, id, n)
        }
        "kill" => {
            let Some(id) = tail.first() else {
                return Err("usage: bg kill <job-id>".to_string());
            };
            let rec = kill_job(&job_dir, id)?;
            Ok(format!("killed {} (state={})", rec.id, rec.state.as_str()))
        }
        other => Err(format!("unknown subcommand `{other}`\n{USAGE}")),
    }
}

fn resolve_job_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(env_p) = std::env::var_os(AETHER_JOB_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(env_p));
    }
    let paths = AppPaths::resolve();
    Ok(paths.state_dir.join("jobs").join("default"))
}
