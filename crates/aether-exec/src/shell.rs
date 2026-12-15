use crate::compact::compact_shell_output;
use crate::policy::{PolicyError, PolicyGate};
use crate::sandbox::{build_macos_sbpl, macos_seatbelt_available, SandboxConfig, SandboxError};
use aether_core::BlobStore;
use std::process::Stdio;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const MAX_RAM_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ShellError {
    #[error("policy error: {0}")]
    Policy(#[from] PolicyError),
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("sandbox unavailable on host for strict MacOsSeatbelt mode")]
    SandboxUnavailable,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("command timed out after {0}s")]
    TimedOut(u64),
}

#[derive(Debug, Clone)]
pub struct ShellOutcome {
    pub exit_code: i32,
    pub output: String,
    pub elapsed_ms: u64,
    pub truncated_ram_cap: bool,
}

pub async fn run_shell(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: u64,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
) -> Result<ShellOutcome, ShellError> {
    gate.check_shell(cmd)?;
    let started = Instant::now();
    let timeout_dur = Duration::from_secs(timeout_s.max(1));

    let use_seatbelt = match sandbox {
        SandboxConfig::None => false,
        SandboxConfig::MacOsSeatbelt => {
            if !macos_seatbelt_available() {
                return Err(ShellError::SandboxUnavailable);
            }
            true
        }
        SandboxConfig::Auto => macos_seatbelt_available(),
    };

    let mut command = if use_seatbelt && cfg!(target_os = "macos") {
        let profile = build_macos_sbpl(gate.workspace(), gate.policy())?;
        let mut c = Command::new("/usr/bin/sandbox-exec");
        c.arg("-p").arg(profile).arg("/bin/sh").arg("-c").arg(cmd);
        c
    } else {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        c
    };

    command.env_clear();
    for var in [
        "PATH",
        "HOME",
        "TERM",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "USER",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "CARGO_TARGET_DIR",
        "GOCACHE",
        "GOPATH",
        "GOMODCACHE",
        "PYTHONDONTWRITEBYTECODE",
    ] {
        if let Ok(val) = std::env::var(var) {
            command.env(var, val);
        }
    }
    if use_seatbelt && cfg!(target_os = "macos") {
        command.env("TMPDIR", "/tmp");
        command.env("GOCACHE", "/tmp/aether-gocache");
        command.env("GOPATH", "/tmp/aether-gopath");
    }

    command
        .current_dir(gate.workspace())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let mut child = command.spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let out_task = tokio::spawn(async move { read_capped(stdout, MAX_RAM_CAPTURE_BYTES).await });
    let err_task = tokio::spawn(async move { read_capped(stderr, MAX_RAM_CAPTURE_BYTES).await });

    let exec_res = tokio::time::timeout(timeout_dur, async {
        let status = child.wait().await?;
        let mut out_join = out_task;
        let mut err_join = err_task;
        let out_res = tokio::time::timeout(Duration::from_millis(100), &mut out_join).await;
        let err_res = tokio::time::timeout(Duration::from_millis(100), &mut err_join).await;

        let (out_bytes, out_capped) = match out_res {
            Ok(Ok(v)) => v,
            _ => {
                if let Some(p) = pid {
                    kill_process_group(p as i32);
                }
                tokio::time::timeout(Duration::from_millis(250), out_join)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default()
            }
        };
        let (err_bytes, err_capped) = match err_res {
            Ok(Ok(v)) => v,
            _ => {
                if let Some(p) = pid {
                    kill_process_group(p as i32);
                }
                tokio::time::timeout(Duration::from_millis(250), err_join)
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or_default()
            }
        };
        Ok::<_, std::io::Error>((status, out_bytes, out_capped, err_bytes, err_capped))
    })
    .await;

    let (status, out_bytes, out_capped, err_bytes, err_capped) = match exec_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => {
            if let Some(p) = pid {
                kill_process_group(p as i32);
            }
            let _ = child.kill().await;
            return Err(ShellError::TimedOut(timeout_s.max(1)));
        }
    };

    if let Some(p) = pid {
        kill_process_group(p as i32);
    }

    let mut combined = out_bytes;
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&err_bytes);
    }

    let exit_code = status.code().unwrap_or(-1);
    let compacted = compact_shell_output(cmd, &combined, exit_code, blobs);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let body = if exit_code == 0 {
        if compacted.is_empty() {
            format!("[exit=0, {elapsed_ms}ms]")
        } else {
            compacted
        }
    } else {
        format!("[exit={exit_code}, {elapsed_ms}ms]\n{compacted}")
    };

    Ok(ShellOutcome {
        exit_code,
        output: body,
        elapsed_ms,
        truncated_ram_cap: out_capped || err_capped,
    })
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    reader_opt: Option<R>,
    cap: usize,
) -> (Vec<u8>, bool) {
    let Some(mut reader) = reader_opt else {
        return (Vec::new(), false);
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut capped = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        capped = true;
                    }
                } else {
                    capped = true;
                }
            }
            Err(_) => break,
        }
    }
    (buf, capped)
}

#[cfg(unix)]
fn kill_process_group(pgid: i32) {
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: i32) {}
