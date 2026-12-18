use crate::compact::compact_shell_output;
use crate::policy::{PolicyError, PolicyGate, SandboxPolicy};
use crate::sandbox::{build_macos_sbpl_with_vault, macos_seatbelt_available, SandboxConfig, SandboxError};
use crate::supervisor::{
    CancelScope, ControlCmd, SpawnSpec, SupervisedProcess, SupervisorEvent, SupervisorLauncher,
};
use aether_core::BlobStore;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_RAM_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const CANCEL_EVENT_WAIT: Duration = Duration::from_secs(3);
const HELPER_EXIT_WAIT: Duration = Duration::from_millis(2_500);
const STDIO_EOF_VERIFY_WAIT: Duration = Duration::from_millis(400);
const TIMEOUT_EXIT_CODE: i32 = 124;
const ENV_PASSTHROUGH_VAR: &str = "AETHER_ENV_PASSTHROUGH";
const SHIM_DIR_PREFIX: &str = "aether-red-bin-";

type CaptureSink = Arc<Mutex<Vec<u8>>>;
type CaptureResult = Result<(Vec<u8>, bool), String>;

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
    #[error("command timed out after {secs}s\n{partial}")]
    TimedOutWithPartial { secs: u64, partial: String },
    #[error("command cancelled ({0})")]
    Cancelled(CancelScope),
    #[error("command cancellation unconfirmed: {0}")]
    CancelUnconfirmed(String),
}

#[derive(Debug, Clone)]
pub struct ShellOutcome {
    pub exit_code: i32,
    pub output: String,
    pub elapsed_ms: u64,
    pub truncated_ram_cap: bool,
}

pub(crate) trait DrainStatus {
    fn io_ok(&self) -> bool;
}

impl DrainStatus for () {
    fn io_ok(&self) -> bool {
        true
    }
}

impl<T> DrainStatus for Result<T, String> {
    fn io_ok(&self) -> bool {
        self.is_ok()
    }
}

pub(crate) struct AbortOnDrop<T> {
    handle: Option<JoinHandle<T>>,
    completed_ok: bool,
}

impl<T> AbortOnDrop<T> {
    pub(crate) fn new(handle: JoinHandle<T>) -> Self {
        Self {
            handle: Some(handle),
            completed_ok: false,
        }
    }

    pub(crate) fn abort(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }

    pub(crate) fn was_completed_ok(&self) -> bool {
        self.completed_ok
    }

    pub(crate) async fn join_with_timeout(&mut self, dur: Duration) -> Result<T, bool>
    where
        T: DrainStatus,
    {
        let Some(handle) = self.handle.as_mut() else {
            return Err(true);
        };
        match tokio::time::timeout(dur, handle).await {
            Ok(Ok(val)) => {
                self.handle = None;
                self.completed_ok = val.io_ok();
                Ok(val)
            }
            Ok(Err(_)) => {
                self.handle = None;
                self.completed_ok = false;
                Err(true)
            }
            Err(_) => Err(false),
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

pub(crate) fn is_cancelled(cancel_rx: &Option<watch::Receiver<bool>>) -> bool {
    cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
}

pub(crate) async fn wait_cancelled(cancel_rx: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = cancel_rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
            return;
        }
    }
}

pub async fn run_shell(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: u64,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_options(
        cmd,
        gate,
        (timeout_s > 0).then_some(timeout_s),
        sandbox,
        blobs,
        None,
        &SupervisorLauncher::resolve_default(),
        None,
    )
    .await
}

pub async fn run_shell_with_vault(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: u64,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_options(
        cmd,
        gate,
        (timeout_s > 0).then_some(timeout_s),
        sandbox,
        blobs,
        vault_dir,
        &SupervisorLauncher::resolve_default(),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_cancellable(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: u64,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_options(
        cmd,
        gate,
        (timeout_s > 0).then_some(timeout_s),
        sandbox,
        blobs,
        vault_dir,
        &SupervisorLauncher::resolve_default(),
        cancel_rx,
    )
    .await
}

pub async fn run_shell_with_options(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: Option<u64>,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_options(
        cmd,
        gate,
        timeout_s.filter(|&s| s > 0),
        sandbox,
        blobs,
        None,
        &SupervisorLauncher::resolve_default(),
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_supervised(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: u64,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    launcher: &SupervisorLauncher,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_options(
        cmd,
        gate,
        (timeout_s > 0).then_some(timeout_s),
        sandbox,
        blobs,
        vault_dir,
        launcher,
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_supervised_options(
    cmd: &str,
    gate: &PolicyGate,
    timeout_s: Option<u64>,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    launcher: &SupervisorLauncher,
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_in_cwd(
        cmd,
        gate,
        None,
        timeout_s,
        sandbox,
        blobs,
        vault_dir,
        launcher,
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_supervised_in_cwd(
    cmd: &str,
    gate: &PolicyGate,
    cwd_override: Option<&Path>,
    timeout_s: Option<u64>,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    launcher: &SupervisorLauncher,
    mut cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    if is_cancelled(&cancel_rx) {
        return Err(ShellError::Cancelled(CancelScope::NoSubprocess));
    }
    let started = Instant::now();
    let effective_timeout_s = timeout_s.filter(|&s| s > 0);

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
    gate.check_shell_with_seatbelt(cmd, use_seatbelt && cfg!(target_os = "macos"))?;

    let (program, args) = if use_seatbelt && cfg!(target_os = "macos") {
        let profile = build_macos_sbpl_with_vault(gate.workspace(), gate.policy(), vault_dir)?;
        (
            "/usr/bin/sandbox-exec".to_string(),
            vec![
                "-p".to_string(),
                profile,
                "/bin/sh".to_string(),
                "-c".to_string(),
                cmd.to_string(),
            ],
        )
    } else {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), cmd.to_string()],
        )
    };

    let mut env: Vec<(String, String)> = Vec::new();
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
            env.push((var.to_string(), val));
        }
    }
    if let Ok(extra) = std::env::var(ENV_PASSTHROUGH_VAR) {
        for name in extra.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if matches!(name, "AETHER_WORKSPACE" | "AETHER_SANDBOX_POLICY")
                || env.iter().any(|(k, _)| k == name)
            {
                continue;
            }
            if let Ok(val) = std::env::var(name) {
                env.push((name.to_string(), val));
            }
        }
    }
    if use_seatbelt && cfg!(target_os = "macos") {
        env.retain(|(k, _)| !matches!(k.as_str(), "TMPDIR" | "GOCACHE" | "GOPATH"));
        env.push(("TMPDIR".into(), "/tmp".into()));
        env.push(("GOCACHE".into(), "/tmp/aether-gocache".into()));
        env.push(("GOPATH".into(), "/tmp/aether-gopath".into()));
    }
    if let Some(shim_dir) = ensure_apply_patch_shim() {
        let shim_str = shim_dir.display().to_string();
        if let Some((_, path_val)) = env.iter_mut().find(|(k, _)| k == "PATH") {
            *path_val = format!("{shim_str}:{path_val}");
        } else {
            env.push(("PATH".into(), shim_str));
        }
    }
    let effective_cwd = cwd_override.unwrap_or_else(|| gate.workspace());
    env.push(("AETHER_WORKSPACE".into(), gate.workspace().display().to_string()));
    let policy_str = match gate.policy() {
        SandboxPolicy::ReadOnly => "read_only",
        SandboxPolicy::WorkspaceWrite => "workspace_write",
        SandboxPolicy::FullAccess => "full_access",
    };
    env.push(("AETHER_SANDBOX_POLICY".into(), policy_str.to_string()));

    let spec = SpawnSpec {
        program,
        args,
        cwd: effective_cwd.display().to_string(),
        env,
        timeout_ms: effective_timeout_s.map_or(0, |s| s.saturating_mul(1000)),
        cancel_grace_ms: 1500,
        drain_grace_ms: 500,
    };

    let mut sup = SupervisedProcess::spawn(launcher, spec, false)
        .await
        .map_err(|reason| ShellError::CancelUnconfirmed(format!("supervisor start failed: {reason}")))?;

    let stdout = sup.take_stdout();
    let stderr = sup.take_stderr();
    let out_sink: CaptureSink = Arc::new(Mutex::new(Vec::new()));
    let err_sink: CaptureSink = Arc::new(Mutex::new(Vec::new()));
    let out_task_sink = Arc::clone(&out_sink);
    let err_task_sink = Arc::clone(&err_sink);
    let mut out_task = AbortOnDrop::new(tokio::spawn(async move {
        read_capped_into(stdout, MAX_RAM_CAPTURE_BYTES, out_task_sink).await
    }));
    let mut err_task = AbortOnDrop::new(tokio::spawn(async move {
        read_capped_into(stderr, MAX_RAM_CAPTURE_BYTES, err_task_sink).await
    }));

    loop {
        enum WaitStep {
            Cancelled,
            Event(Result<Option<SupervisorEvent>, String>),
        }
        let step = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => WaitStep::Cancelled,
            ev = sup.next_event() => WaitStep::Event(ev),
        };
        match step {
            WaitStep::Cancelled => {
                return Err(finish_cancel_wait(&mut sup, &mut out_task, &mut err_task).await);
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Spawned))) => continue,
            WaitStep::Event(Ok(Some(SupervisorEvent::ChildExited))) => {
                if is_cancelled(&cancel_rx) {
                    return Err(finish_cancel_wait(&mut sup, &mut out_task, &mut err_task).await);
                }
                let (out_res, err_res) = tokio::join!(
                    out_task.join_with_timeout(Duration::from_millis(100)),
                    err_task.join_with_timeout(Duration::from_millis(100)),
                );
                let mut io_failed = false;
                let mut out_done = match out_res {
                    Ok(Ok(v)) => Some(v),
                    Ok(Err(_)) | Err(true) => {
                        io_failed = true;
                        Some((Vec::new(), false))
                    }
                    Err(false) => None,
                };
                let mut err_done = match err_res {
                    Ok(Ok(v)) => Some(v),
                    Ok(Err(_)) | Err(true) => {
                        io_failed = true;
                        Some((Vec::new(), false))
                    }
                    Err(false) => None,
                };
                let mut pipes_closed_cleanly = !io_failed;
                let mut pre_reaped: Option<(i32, bool)> = None;
                if out_done.is_none() || err_done.is_none() {
                    if let Err(send_err) = sup.send_cmd(&ControlCmd::KillGroup).await {
                        match await_reaped(&mut sup).await {
                            Ok((code, true)) => {
                                pre_reaped = Some((code, true));
                            }
                            Ok((_, false)) => {
                                out_task.abort();
                                err_task.abort();
                                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                                return Err(ShellError::CancelUnconfirmed(
                                    "child reaped without pinned process-group cleanup signal".into(),
                                ));
                            }
                            Err(ev_err) => {
                                out_task.abort();
                                err_task.abort();
                                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                                return Err(ShellError::CancelUnconfirmed(if ev_err.contains("before confirming reap") {
                                    send_err
                                } else {
                                    ev_err
                                }));
                            }
                        }
                    }
                    let wait_out = async {
                        if out_done.is_none() {
                            Some(out_task.join_with_timeout(Duration::from_millis(250)).await)
                        } else {
                            None
                        }
                    };
                    let wait_err = async {
                        if err_done.is_none() {
                            Some(err_task.join_with_timeout(Duration::from_millis(250)).await)
                        } else {
                            None
                        }
                    };
                    let (out_retry, err_retry) = tokio::join!(wait_out, wait_err);
                    if let Some(res) = out_retry {
                        match res {
                            Ok(Ok(v)) => out_done = Some(v),
                            Ok(Err(_)) | Err(true) => {
                                pipes_closed_cleanly = false;
                                out_done = Some((Vec::new(), false));
                            }
                            Err(false) => {
                                pipes_closed_cleanly = false;
                                out_task.abort();
                            }
                        }
                    }
                    if let Some(res) = err_retry {
                        match res {
                            Ok(Ok(v)) => err_done = Some(v),
                            Ok(Err(_)) | Err(true) => {
                                pipes_closed_cleanly = false;
                                err_done = Some((Vec::new(), false));
                            }
                            Err(false) => {
                                pipes_closed_cleanly = false;
                                err_task.abort();
                            }
                        }
                    }
                }

                if is_cancelled(&cancel_rx) {
                    if let Some((_, signaled)) = pre_reaped {
                        sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                        if signaled && pipes_closed_cleanly {
                            return Err(ShellError::Cancelled(
                                CancelScope::DirectChildAndPinnedPgid,
                            ));
                        }
                        return Err(ShellError::CancelUnconfirmed(
                            "child reaped during cancellation with incomplete process-group cleanup"
                                .into(),
                        ));
                    }
                    return Err(finish_cancel_wait(&mut sup, &mut out_task, &mut err_task).await);
                }
                let exit_code = if let Some((code, signaled)) = pre_reaped {
                    sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                    if !signaled {
                        return Err(ShellError::CancelUnconfirmed(
                            "child reaped without pinned process-group cleanup signal".into(),
                        ));
                    }
                    code
                } else {
                    let send_res = sup.send_cmd(&ControlCmd::CleanupAndReap).await;
                    let reaped_res = await_reaped(&mut sup).await;
                    sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                    match reaped_res {
                        Ok((code, true)) => code,
                        Ok((_, false)) => {
                            return Err(ShellError::CancelUnconfirmed(
                                "child reaped without pinned process-group cleanup signal".into(),
                            ));
                        }
                        Err(ev_err) => {
                            if let Err(send_err) = send_res {
                                return Err(ShellError::CancelUnconfirmed(
                                    if ev_err.contains("before confirming reap") {
                                        send_err
                                    } else {
                                        ev_err
                                    },
                                ));
                            }
                            return Err(ShellError::CancelUnconfirmed(ev_err));
                        }
                    }
                };

                if !pipes_closed_cleanly {
                    return Err(ShellError::CancelUnconfirmed(
                        "direct child exited but stdio pipe remained open after process-group cleanup; escaped descendant suspected".into(),
                    ));
                }

                let (out_bytes, out_capped) = out_done.unwrap_or_default();
                let (err_bytes, err_capped) = err_done.unwrap_or_default();
                return Ok(format_shell_outcome(
                    cmd,
                    out_bytes,
                    out_capped,
                    err_bytes,
                    err_capped,
                    exit_code,
                    blobs,
                    started,
                ));
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled,
            }))) => {
                let (out_res, err_res) = tokio::join!(
                    out_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
                    err_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
                );
                let out_pair = match out_res {
                    Ok(Ok(v)) => Some(v),
                    _ => {
                        out_task.abort();
                        None
                    }
                };
                let err_pair = match err_res {
                    Ok(Ok(v)) => Some(v),
                    _ => {
                        err_task.abort();
                        None
                    }
                };
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                if !pgid_signaled {
                    return Err(ShellError::CancelUnconfirmed(
                        "child reaped without pinned process-group cleanup signal".into(),
                    ));
                }
                let (Some((out_bytes, out_capped)), Some((err_bytes, err_capped))) =
                    (out_pair, err_pair)
                else {
                    return Err(ShellError::CancelUnconfirmed(
                        "child reaped but stdio pipe remained open; escaped descendant suspected"
                            .into(),
                    ));
                };
                if is_cancelled(&cancel_rx) {
                    return Err(ShellError::Cancelled(
                        CancelScope::DirectChildAndPinnedPgid,
                    ));
                }
                return Ok(format_shell_outcome(
                    cmd,
                    out_bytes,
                    out_capped,
                    err_bytes,
                    err_capped,
                    exit_code,
                    blobs,
                    started,
                ));
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::TimedOut {
                direct_child_reaped: true,
                pgid_signaled: true,
                ..
            }))) => {
                let (out_res, err_res) = tokio::join!(
                    out_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
                    err_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
                );
                let (out_eof, out_partial) = settle_capture(out_res, &mut out_task, &out_sink);
                let (err_eof, err_partial) = settle_capture(err_res, &mut err_task, &err_sink);
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                let secs = effective_timeout_s.unwrap_or(0);
                if out_eof && err_eof {
                    return Err(timed_out_error(cmd, secs, out_partial, err_partial, blobs));
                }
                return Err(ShellError::CancelUnconfirmed(format!(
                    "command timed out after {secs}s and stdio pipe remained open; escaped descendant suspected"
                )));
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Cancelled {
                direct_child_reaped: true,
                pgid_signaled: true,
                scope,
                ..
            }))) => {
                let eof_ok = verify_stdio_eof_and_abort(&mut out_task, &mut err_task).await;
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                if eof_ok {
                    return Err(ShellError::Cancelled(scope));
                }
                return Err(ShellError::CancelUnconfirmed(
                    "stdio pipe remained open after cancellation; escaped descendant suspected".into(),
                ));
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return Err(ShellError::CancelUnconfirmed(reason));
            }
            WaitStep::Event(Ok(Some(_other))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return Err(ShellError::CancelUnconfirmed(
                    "unexpected supervisor terminal state".into(),
                ));
            }
            WaitStep::Event(Ok(None)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return Err(ShellError::CancelUnconfirmed(
                    "supervisor exited prematurely without terminal status".into(),
                ));
            }
            WaitStep::Event(Err(reason)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return Err(ShellError::CancelUnconfirmed(reason));
            }
        }
    }
}

async fn await_reaped(sup: &mut SupervisedProcess) -> Result<(i32, bool), String> {
    let deadline = tokio::time::Instant::now() + CANCEL_EVENT_WAIT;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for supervisor Reaped event".into());
        }
        match tokio::time::timeout(rem, sup.next_event()).await {
            Ok(Ok(Some(SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled,
            }))) => return Ok((exit_code, pgid_signaled)),
            Ok(Ok(Some(SupervisorEvent::ChildExited | SupervisorEvent::Spawned))) => continue,
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => return Err(reason),
            Ok(Ok(Some(other))) => return Err(format!("unexpected supervisor event: {other:?}")),
            Ok(Ok(None)) => return Err("supervisor exited before confirming reap".into()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("timed out waiting for supervisor Reaped event".into()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_shell_outcome(
    cmd: &str,
    out_bytes: Vec<u8>,
    out_capped: bool,
    err_bytes: Vec<u8>,
    err_capped: bool,
    exit_code: i32,
    blobs: &BlobStore,
    started: Instant,
) -> ShellOutcome {
    let combined = combine_streams(out_bytes, err_bytes);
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
    ShellOutcome {
        exit_code,
        output: body,
        elapsed_ms,
        truncated_ram_cap: out_capped || err_capped,
    }
}

fn combine_streams(out_bytes: Vec<u8>, err_bytes: Vec<u8>) -> Vec<u8> {
    let mut combined = out_bytes;
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&err_bytes);
    }
    combined
}

fn take_capture(sink: &CaptureSink) -> Vec<u8> {
    std::mem::take(&mut *sink.lock().unwrap_or_else(|e| e.into_inner()))
}

fn settle_capture(
    res: Result<CaptureResult, bool>,
    task: &mut AbortOnDrop<CaptureResult>,
    sink: &CaptureSink,
) -> (bool, Vec<u8>) {
    let eof = match &res {
        Ok(v) => v.is_ok(),
        Err(false) => false,
        Err(true) => task.was_completed_ok(),
    };
    if !eof {
        task.abort();
    }
    let bytes = match res {
        Ok(Ok((bytes, _))) => bytes,
        _ => take_capture(sink),
    };
    (eof, bytes)
}

fn timed_out_error(
    cmd: &str,
    secs: u64,
    out_bytes: Vec<u8>,
    err_bytes: Vec<u8>,
    blobs: &BlobStore,
) -> ShellError {
    let combined = combine_streams(out_bytes, err_bytes);
    if combined.is_empty() {
        return ShellError::TimedOut(secs);
    }
    let folded = compact_shell_output(cmd, &combined, TIMEOUT_EXIT_CODE, blobs);
    let partial = folded.trim_end().to_string();
    if partial.is_empty() {
        return ShellError::TimedOut(secs);
    }
    ShellError::TimedOutWithPartial { secs, partial }
}

pub(crate) async fn verify_stdio_eof_and_abort<T: DrainStatus>(
    out_task: &mut AbortOnDrop<T>,
    err_task: &mut AbortOnDrop<T>,
) -> bool {
    let (out_res, err_res) = tokio::join!(
        out_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
        err_task.join_with_timeout(STDIO_EOF_VERIFY_WAIT),
    );
    let out_eof = match &out_res {
        Ok(v) => v.io_ok(),
        Err(false) => false,
        Err(true) => out_task.was_completed_ok(),
    };
    let err_eof = match &err_res {
        Ok(v) => v.io_ok(),
        Err(false) => false,
        Err(true) => err_task.was_completed_ok(),
    };
    if !out_eof {
        out_task.abort();
    }
    if !err_eof {
        err_task.abort();
    }
    out_eof && err_eof
}

async fn finish_cancel_wait(
    sup: &mut SupervisedProcess,
    out_task: &mut AbortOnDrop<Result<(Vec<u8>, bool), String>>,
    err_task: &mut AbortOnDrop<Result<(Vec<u8>, bool), String>>,
) -> ShellError {
    let send_err = sup.send_cancel_once().await.err();
    let deadline = tokio::time::Instant::now() + CANCEL_EVENT_WAIT;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            out_task.abort();
            err_task.abort();
            sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
            return ShellError::CancelUnconfirmed(
                send_err.unwrap_or_else(|| "timed out waiting for supervisor cancellation confirmation".into()),
            );
        }
        match tokio::time::timeout(rem, sup.next_event()).await {
            Ok(Ok(Some(SupervisorEvent::ChildExited | SupervisorEvent::Spawned))) => continue,
            Ok(Ok(Some(SupervisorEvent::Cancelled {
                direct_child_reaped: true,
                pgid_signaled: true,
                scope,
                ..
            })))
            | Ok(Ok(Some(SupervisorEvent::TimedOut {
                direct_child_reaped: true,
                pgid_signaled: true,
                scope,
                ..
            }))) => {
                let eof_ok = verify_stdio_eof_and_abort(out_task, err_task).await;
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                if eof_ok {
                    return ShellError::Cancelled(scope);
                }
                return ShellError::CancelUnconfirmed(
                    "stdio pipe remained open after direct child exit; escaped descendant suspected".into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: true,
                ..
            }))) => {
                let eof_ok = verify_stdio_eof_and_abort(out_task, err_task).await;
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                if eof_ok {
                    return ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid);
                }
                return ShellError::CancelUnconfirmed(
                    "stdio pipe remained open after child reap; escaped descendant suspected".into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: false,
                ..
            }))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(
                    "child exited and reaped before pinned process-group cancel signal was applied"
                        .into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(reason);
            }
            Ok(Ok(Some(other))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(format!(
                    "unexpected supervisor cancel event: {other:?}"
                ));
            }
            Ok(Ok(None)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(
                    send_err.unwrap_or_else(|| "supervisor exited before confirming cancellation".into()),
                );
            }
            Ok(Err(reason)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(reason);
            }
            Err(_) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                return ShellError::CancelUnconfirmed(
                    send_err.unwrap_or_else(|| "timed out waiting for supervisor cancellation confirmation".into()),
                );
            }
        }
    }
}

pub(crate) async fn read_capped<R: AsyncRead + Unpin>(
    reader_opt: Option<R>,
    cap: usize,
) -> Result<(Vec<u8>, bool), String> {
    read_capped_into(reader_opt, cap, Arc::new(Mutex::new(Vec::new()))).await
}

async fn read_capped_into<R: AsyncRead + Unpin>(
    reader_opt: Option<R>,
    cap: usize,
    sink: CaptureSink,
) -> Result<(Vec<u8>, bool), String> {
    let Some(mut reader) = reader_opt else {
        return Ok((Vec::new(), false));
    };
    let mut chunk = [0u8; 8192];
    let mut capped = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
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
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("pipe read error: {e}")),
        }
    }
    Ok((take_capture(&sink), capped))
}

fn shim_dir_key(exe: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(exe.to_string_lossy().as_bytes());
    if let Ok(meta) = std::fs::metadata(exe) {
        hasher.update(&meta.len().to_le_bytes());
        if let Some(nanos) = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
        {
            hasher.update(&nanos.to_le_bytes());
        }
    }
    let hex = hasher.finalize().to_hex().to_string();
    hex[..12].to_string()
}

fn shim_dir_for_exe(base: &Path, exe: &Path) -> Option<PathBuf> {
    let dir = base.join(format!("{SHIM_DIR_PREFIX}{}", shim_dir_key(exe)));
    std::fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(&dir).ok()?;
        if meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let link = dir.join("apply_patch");
    #[cfg(unix)]
    {
        if std::fs::read_link(&link).is_ok_and(|target| target == exe) {
            return Some(dir);
        }
        let staging = dir.join(format!(".apply_patch-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(exe, &staging).ok()?;
        if std::fs::rename(&staging, &link).is_err() {
            let _ = std::fs::remove_file(&staging);
            return None;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = &link;
    }
    Some(dir)
}

fn ensure_apply_patch_shim() -> Option<PathBuf> {
    static SHIM_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    SHIM_DIR
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            shim_dir_for_exe(&std::env::temp_dir(), &exe)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }

        fn clear(key: &'static str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[tokio::test]
    async fn timeout_returns_folded_partial_stdout_and_stderr() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

        let res = run_shell_with_options(
            "echo PARTIAL_TIMEOUT_OK; sleep 5",
            &gate,
            Some(1),
            SandboxConfig::None,
            &blobs,
            None,
        )
        .await;
        let err = res.unwrap_err();
        assert!(
            matches!(&err, ShellError::TimedOutWithPartial { secs: 1, partial } if partial.contains("PARTIAL_TIMEOUT_OK")),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.starts_with("command timed out after 1s\n"), "{text}");
        assert!(text.contains("PARTIAL_TIMEOUT_OK"), "{text}");

        let both = run_shell_with_options(
            "echo OUT_PARTIAL; echo ERR_PARTIAL >&2; sleep 5",
            &gate,
            Some(1),
            SandboxConfig::None,
            &blobs,
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(both.contains("OUT_PARTIAL") && both.contains("ERR_PARTIAL"), "{both}");

        let silent = run_shell_with_options(
            "sleep 5",
            &gate,
            Some(1),
            SandboxConfig::None,
            &blobs,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(silent, ShellError::TimedOut(1)), "{silent:?}");
        assert_eq!(silent.to_string(), "command timed out after 1s");
    }

    #[test]
    fn apply_patch_shim_dir_is_stable_and_keyed_by_exe_identity() {
        let base = tempdir().unwrap();
        let exe = base.path().join("fake-aether");
        std::fs::write(&exe, b"bin").unwrap();

        let first = shim_dir_for_exe(base.path(), &exe).unwrap();
        let second = shim_dir_for_exe(base.path(), &exe).unwrap();
        assert_eq!(first, second);
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        let key = name.strip_prefix("aether-red-bin-").unwrap();
        assert_eq!(key.len(), 12);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(first.join("apply_patch")).unwrap(), exe);

        let shim_dirs = || {
            std::fs::read_dir(base.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("aether-red-bin-"))
                .count()
        };
        assert_eq!(shim_dirs(), 1);

        let other = base.path().join("other-aether");
        std::fs::write(&other, b"bin").unwrap();
        assert_ne!(shim_dir_for_exe(base.path(), &other).unwrap(), first);

        std::fs::write(&exe, b"a much longer binary image").unwrap();
        assert_ne!(shim_dir_for_exe(base.path(), &exe).unwrap(), first);

        let live_a = ensure_apply_patch_shim();
        let live_b = ensure_apply_patch_shim();
        assert_eq!(live_a, live_b);
        if let Some(dir) = live_a {
            assert!(dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aether-red-bin-"));
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn env_passthrough_is_opt_in_and_trims_names() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let _alpha = EnvGuard::set("AETHER_PT_ALPHA", "alpha-ok");
        let _beta = EnvGuard::set("AETHER_PT_BETA", "beta-ok");
        let _hidden = EnvGuard::set("AETHER_PT_HIDDEN", "hidden-leak");
        let probe = "echo \"A=$AETHER_PT_ALPHA B=$AETHER_PT_BETA H=$AETHER_PT_HIDDEN\"";

        {
            let _off = EnvGuard::clear("AETHER_ENV_PASSTHROUGH");
            let out = run_shell(probe, &gate, 10, SandboxConfig::None, &blobs)
                .await
                .unwrap();
            assert_eq!(out.output.trim(), "A= B= H=", "{}", out.output);
        }

        {
            let _on = EnvGuard::set(
                "AETHER_ENV_PASSTHROUGH",
                " AETHER_PT_ALPHA , ,AETHER_PT_BETA,AETHER_PT_MISSING,",
            );
            let out = run_shell(probe, &gate, 10, SandboxConfig::None, &blobs)
                .await
                .unwrap();
            assert_eq!(
                out.output.trim(),
                "A=alpha-ok B=beta-ok H=",
                "{}",
                out.output
            );
            assert!(!out.output.contains("hidden-leak"));
        }
    }
}
