use crate::compact::compact_shell_output;
use crate::status::{mark_phase, unix_ms_now, ExecPhase, ExecStatusFile};
use crate::supervisor::{
    CancelScope, ControlCmd, SpawnSpec, SupervisedProcess, SupervisorEvent, SupervisorLauncher,
};
use aether_core::BlobStore;
use aether_policy::sandbox::{
    build_macos_sbpl_with_extras, macos_seatbelt_available, readonly_scratch_is_isolated,
    SandboxConfig, SandboxError,
};
use aether_policy::{PolicyError, PolicyGate, SandboxPolicy};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_RAM_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const CANCEL_EVENT_WAIT: Duration = Duration::from_secs(3);
const HELPER_EXIT_WAIT: Duration = Duration::from_millis(2_500);
const STDIO_EOF_VERIFY_WAIT: Duration = Duration::from_millis(800);
const EXEC_STATUS_TICK: Duration = Duration::from_secs(1);
const TIMEOUT_EXIT_CODE: i32 = 124;
const ENV_PASSTHROUGH_VAR: &str = "AETHER_ENV_PASSTHROUGH";
const SHIM_DIR_PREFIX: &str = "aether-red-bin-";
const SHELL_OVERRIDE_VAR: &str = "AETHER_SHELL";
const POSIX_SHELL_PATH: &str = "/bin/sh";
const PATH_LIST_SEPARATOR: char = if cfg!(windows) { ';' } else { ':' };
const WINDOWS_COMMAND_LINE_MAX: usize = 32_767;
const CMD_EXE_COMMAND_MAX: usize = 8_191;
const SH_COMMAND_ENV_VAR: &str = "AETHER_SH_CMD";
const SH_COMMAND_EVAL_SCRIPT: &str =
    r#"_aether_cmd=$AETHER_SH_CMD; unset AETHER_SH_CMD; eval "$_aether_cmd""#;
const CMD_FALLBACK_NOTE: &str = "[note: POSIX sh not found, command ran via cmd.exe; install Git for Windows or set AETHER_SHELL to an absolute sh.exe path for POSIX syntax]";
const CMD_READONLY_REFUSAL: &str = "ReadOnly cannot be enforced through cmd.exe because the static filter only validates POSIX syntax; install Git for Windows or set AETHER_SHELL to an absolute sh.exe or bash.exe path";
const BASE_ENV_ALLOWLIST: &[&str] = &[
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
];
const WINDOWS_ENV_ALLOWLIST: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "USERNAME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];
#[cfg(unix)]
const SESSION_TMP_PREFIX: &str = "aether-tmp-";
#[cfg(unix)]
const RO_MKTEMP_SHIM: &str = r#"#!/bin/sh
real=/usr/bin/mktemp
[ -x "$real" ] || real=/bin/mktemp
[ -n "$TMPDIR" ] || exec "$real" "$@"
bare=1
skip=0
ended=0
for a in "$@"; do
  if [ "$skip" -eq 1 ]; then
    skip=0
    continue
  fi
  if [ "$ended" -eq 1 ]; then
    bare=0
    continue
  fi
  case "$a" in
    --) ended=1 ;;
    --tmpdir|--tmpdir=*) exec "$real" "$@" ;;
    --*) ;;
    -*)
      opts=${a#-}
      while :; do
        case "$opts" in
          [dqu]*) opts=${opts#?} ;;
          *) break ;;
        esac
      done
      case "$opts" in
        p*) exec "$real" "$@" ;;
        t) skip=1 ;;
      esac
      ;;
    *) bare=0 ;;
  esac
done
if [ "$bare" -eq 1 ]; then
  exec "$real" -p "$TMPDIR" "$@"
fi
exec "$real" "$@"
"#;

static CMD_NOTE_SHOWN: AtomicBool = AtomicBool::new(false);

type CaptureSink = Arc<Mutex<Vec<u8>>>;
type CaptureResult = Result<(Vec<u8>, bool), String>;

#[derive(Debug, Error)]
pub enum ShellError {
    #[error("policy error: {0}")]
    Policy(#[from] PolicyError),
    #[error("sandbox error: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("sandbox unavailable: --sandbox strict requires macOS Seatbelt, which is not usable on this host; refusing to run unsandboxed")]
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
    pub reaped_background: u32,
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
    cancel_rx: Option<watch::Receiver<bool>>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_tracked(
        cmd,
        gate,
        cwd_override,
        timeout_s,
        sandbox,
        blobs,
        vault_dir,
        launcher,
        cancel_rx,
        None,
    )
    .await
}

pub const AETHER_LEDGER_PATH_ENV: &str = "AETHER_LEDGER_PATH";
pub const AETHER_JOB_DIR_ENV: &str = "AETHER_JOB_DIR";

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_supervised_tracked(
    cmd: &str,
    gate: &PolicyGate,
    cwd_override: Option<&Path>,
    timeout_s: Option<u64>,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    launcher: &SupervisorLauncher,
    cancel_rx: Option<watch::Receiver<bool>>,
    status_dir: Option<&Path>,
) -> Result<ShellOutcome, ShellError> {
    run_shell_supervised_full(
        cmd,
        gate,
        cwd_override,
        timeout_s,
        sandbox,
        blobs,
        vault_dir,
        launcher,
        cancel_rx,
        status_dir,
        &[],
        &[],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_shell_supervised_full(
    cmd: &str,
    gate: &PolicyGate,
    cwd_override: Option<&Path>,
    timeout_s: Option<u64>,
    sandbox: SandboxConfig,
    blobs: &BlobStore,
    vault_dir: Option<&Path>,
    launcher: &SupervisorLauncher,
    mut cancel_rx: Option<watch::Receiver<bool>>,
    status_dir: Option<&Path>,
    extra_env: &[(String, String)],
    extra_write_dirs: &[PathBuf],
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

    let seatbelt_on = use_seatbelt && cfg!(target_os = "macos");
    let ro_seatbelt = seatbelt_on && gate.policy() == SandboxPolicy::ReadOnly;
    let ro_scratch = ro_seatbelt
        .then(ensure_session_tmp)
        .flatten()
        .filter(|dir| {
            dir.to_str().is_some() && readonly_scratch_is_isolated(gate.workspace(), vault_dir, dir)
        });

    let mut shell_note: Option<&'static str> = None;
    let mut shell_env: Vec<(String, String)> = Vec::new();
    let (program, args) = if seatbelt_on {
        let profile = build_macos_sbpl_with_extras(
            gate.workspace(),
            gate.policy(),
            vault_dir,
            ro_scratch.as_deref(),
            gate.read_roots(),
            gate.write_scratch(),
            extra_write_dirs,
        )?;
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
        let invocation = shell_invocation(cmd, Some(gate.policy()))?;
        shell_note = invocation.note;
        shell_env = invocation.env;
        (invocation.program, invocation.args)
    };

    let mut env: Vec<(String, String)> = Vec::new();
    for var in BASE_ENV_ALLOWLIST
        .iter()
        .chain(windows_env_allowlist().iter())
    {
        if let Ok(val) = std::env::var(var) {
            env.push((var.to_string(), val));
        }
    }
    if let Ok(extra) = std::env::var(ENV_PASSTHROUGH_VAR) {
        for name in extra.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            if matches!(
                name,
                "AETHER_WORKSPACE"
                    | "AETHER_SANDBOX_POLICY"
                    | "AETHER_WRITE_SCRATCH"
                    | "AETHER_LEDGER_PATH"
                    | "AETHER_JOB_DIR"
            ) || env.iter().any(|(k, _)| k == name)
            {
                continue;
            }
            if let Ok(val) = std::env::var(name) {
                env.push((name.to_string(), val));
            }
        }
    }
    if seatbelt_on {
        env.retain(|(k, _)| !matches!(k.as_str(), "TMPDIR" | "GOCACHE" | "GOPATH"));
        if let Some(scratch) = &ro_scratch {
            let dir = scratch.display();
            env.retain(|(k, _)| k != "TMPPREFIX");
            env.push(("TMPDIR".into(), dir.to_string()));
            env.push(("TMPPREFIX".into(), format!("{dir}/zsh")));
            env.push(("GOCACHE".into(), format!("{dir}/gocache")));
            env.push(("GOPATH".into(), format!("{dir}/gopath")));
        } else {
            env.push(("TMPDIR".into(), "/tmp".into()));
            env.push(("GOCACHE".into(), "/tmp/aether-gocache".into()));
            env.push(("GOPATH".into(), "/tmp/aether-gopath".into()));
        }
    }
    if let Some(shim_dir) = ensure_apply_patch_shim() {
        prepend_path_entry(&mut env, &shim_dir);
    }
    if ro_scratch.is_some() {
        if let Some(ro_dir) = ensure_ro_shim_dir() {
            prepend_path_entry(&mut env, &ro_dir);
        }
    }
    if !shell_env.is_empty() {
        env.retain(|(k, _)| !k.eq_ignore_ascii_case(SH_COMMAND_ENV_VAR));
        env.extend(shell_env);
    }
    let effective_cwd = cwd_override.unwrap_or_else(|| gate.workspace());
    env.push(("AETHER_WORKSPACE".into(), native_path_string(gate.workspace())));
    let policy_str = match gate.policy() {
        SandboxPolicy::ReadOnly => "read_only",
        SandboxPolicy::WorkspaceWrite => "workspace_write",
        SandboxPolicy::FullAccess => "full_access",
    };
    env.push(("AETHER_SANDBOX_POLICY".into(), policy_str.to_string()));
    if let Some(dir) = gate.write_scratch() {
        env.push(("AETHER_WRITE_SCRATCH".into(), native_path_string(dir)));
    }
    for (k, v) in extra_env {
        env.retain(|(ek, _)| ek != k);
        env.push((k.clone(), v.clone()));
    }
    #[cfg(windows)]
    demote_windows_apps_in_env(&mut env);

    let spec = SpawnSpec {
        program,
        args,
        cwd: native_path_string(effective_cwd),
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
    let mut status = status_dir.and_then(|dir| ExecStatusFile::start(dir, cmd));
    let activity = status.as_ref().map(|_| Arc::new(AtomicU64::new(0)));
    let out_activity = activity.clone();
    let err_activity = activity.clone();
    let out_sink: CaptureSink = Arc::new(Mutex::new(Vec::new()));
    let err_sink: CaptureSink = Arc::new(Mutex::new(Vec::new()));
    let out_task_sink = Arc::clone(&out_sink);
    let err_task_sink = Arc::clone(&err_sink);
    let mut out_task = AbortOnDrop::new(tokio::spawn(async move {
        read_capped_into(stdout, MAX_RAM_CAPTURE_BYTES, out_task_sink, out_activity).await
    }));
    let mut err_task = AbortOnDrop::new(tokio::spawn(async move {
        read_capped_into(stderr, MAX_RAM_CAPTURE_BYTES, err_task_sink, err_activity).await
    }));
    let mut status_tick = tokio::time::interval(EXEC_STATUS_TICK);
    status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        enum WaitStep {
            Cancelled,
            Event(Result<Option<SupervisorEvent>, String>),
            StatusTick,
        }
        let step = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => WaitStep::Cancelled,
            ev = sup.next_event() => WaitStep::Event(ev),
            _ = status_tick.tick(), if status.is_some() => WaitStep::StatusTick,
        };
        match step {
            WaitStep::StatusTick => {
                if let (Some(file), Some(seen)) = (status.as_mut(), activity.as_ref()) {
                    file.note_output_at(seen.load(Ordering::Relaxed));
                }
                continue;
            }
            WaitStep::Cancelled => {
                mark_phase(&mut status, ExecPhase::Reaping);
                return Err(finish_cancel_wait(&mut sup, &mut out_task, &mut err_task).await);
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Spawned))) => continue,
            WaitStep::Event(Ok(Some(SupervisorEvent::ChildExited))) => {
                mark_phase(&mut status, ExecPhase::Draining);
                if is_cancelled(&cancel_rx) {
                    mark_phase(&mut status, ExecPhase::Reaping);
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
                let mut pre_reaped: Option<(i32, bool, u32)> = None;
                if out_done.is_none() || err_done.is_none() {
                    mark_phase(&mut status, ExecPhase::Reaping);
                    if let Err(send_err) = sup.send_cmd(&ControlCmd::KillGroup).await {
                        match await_reaped(&mut sup).await {
                            Ok((code, true, lingering)) => {
                                pre_reaped = Some((code, true, lingering));
                            }
                            Ok((_, false, _)) => {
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
                    if let Some((_, signaled, _)) = pre_reaped {
                        sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                        if signaled && pipes_closed_cleanly {
                            return Err(ShellError::Cancelled(CancelScope::after_reap()));
                        }
                        return Err(ShellError::CancelUnconfirmed(
                            "child reaped during cancellation with incomplete process-group cleanup"
                                .into(),
                        ));
                    }
                    return Err(finish_cancel_wait(&mut sup, &mut out_task, &mut err_task).await);
                }
                let (exit_code, reaped_background) = if let Some((code, signaled, lingering)) = pre_reaped {
                    sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                    if !signaled {
                        return Err(ShellError::CancelUnconfirmed(
                            "child reaped without pinned process-group cleanup signal".into(),
                        ));
                    }
                    (code, lingering)
                } else {
                    mark_phase(&mut status, ExecPhase::Reaping);
                    let send_res = sup.send_cmd(&ControlCmd::CleanupAndReap).await;
                    let reaped_res = await_reaped(&mut sup).await;
                    sup.wait_helper_exit(HELPER_EXIT_WAIT).await;
                    match reaped_res {
                        Ok((code, true, lingering)) => (code, lingering),
                        Ok((_, false, _)) => {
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
                return Ok(append_shell_note(
                    format_shell_outcome(
                        cmd,
                        out_bytes,
                        out_capped,
                        err_bytes,
                        err_capped,
                        exit_code,
                        reaped_background,
                        ro_seatbelt,
                        blobs,
                        started,
                    ),
                    shell_note,
                ));
            }
            WaitStep::Event(Ok(Some(SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled,
                lingering,
            }))) => {
                mark_phase(&mut status, ExecPhase::Reaping);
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
                    return Err(ShellError::Cancelled(CancelScope::after_reap()));
                }
                return Ok(append_shell_note(
                    format_shell_outcome(
                        cmd,
                        out_bytes,
                        out_capped,
                        err_bytes,
                        err_capped,
                        exit_code,
                        lingering,
                        ro_seatbelt,
                        blobs,
                        started,
                    ),
                    shell_note,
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

fn append_shell_note(outcome: ShellOutcome, note: Option<&'static str>) -> ShellOutcome {
    append_note_once(outcome, note, &CMD_NOTE_SHOWN)
}

fn append_note_once(
    mut outcome: ShellOutcome,
    note: Option<&'static str>,
    shown: &AtomicBool,
) -> ShellOutcome {
    if let Some(note) = note {
        if !shown.swap(true, Ordering::Relaxed) {
            if !outcome.output.ends_with('\n') {
                outcome.output.push('\n');
            }
            outcome.output.push_str(note);
        }
    }
    outcome
}

async fn await_reaped(sup: &mut SupervisedProcess) -> Result<(i32, bool, u32), String> {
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
                lingering,
            }))) => return Ok((exit_code, pgid_signaled, lingering)),
            Ok(Ok(Some(SupervisorEvent::ChildExited | SupervisorEvent::Spawned))) => continue,
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => return Err(reason),
            Ok(Ok(Some(other))) => return Err(format!("unexpected supervisor event: {other:?}")),
            Ok(Ok(None)) => return Err("supervisor exited before confirming reap".into()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("timed out waiting for supervisor Reaped event".into()),
        }
    }
}

const HEREDOC_FAILURE_MARKER: &str = "cannot create temp file for here document";
const HEREDOC_HINT: &str =
    "[hint: macOS /bin/sh heredocs ignore TMPDIR; use zsh -fc '...' or printf ... | cmd]";

#[allow(clippy::too_many_arguments)]
fn format_shell_outcome(
    cmd: &str,
    out_bytes: Vec<u8>,
    out_capped: bool,
    err_bytes: Vec<u8>,
    err_capped: bool,
    exit_code: i32,
    reaped_background: u32,
    ro_seatbelt: bool,
    blobs: &BlobStore,
    started: Instant,
) -> ShellOutcome {
    let combined = combine_streams(out_bytes, err_bytes);
    let compacted = compact_shell_output(cmd, &combined, exit_code, blobs);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut body = if exit_code == 0 {
        if compacted.is_empty() {
            format!("[exit=0, {elapsed_ms}ms]")
        } else {
            compacted
        }
    } else {
        format!("[exit={exit_code}, {elapsed_ms}ms]\n{compacted}")
    };
    if ro_seatbelt && body.contains(HEREDOC_FAILURE_MARKER) {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(HEREDOC_HINT);
    }
    if reaped_background > 0 {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!(
            "[reaped: killed {reaped_background} background process(es) still running at command exit; exec is foreground-only]"
        ));
    }
    ShellOutcome {
        exit_code,
        output: body,
        elapsed_ms,
        truncated_ram_cap: out_capped || err_capped,
        reaped_background,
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
                    return ShellError::Cancelled(CancelScope::after_reap());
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
    read_capped_into(reader_opt, cap, Arc::new(Mutex::new(Vec::new())), None).await
}

async fn read_capped_into<R: AsyncRead + Unpin>(
    reader_opt: Option<R>,
    cap: usize,
    sink: CaptureSink,
    activity: Option<Arc<AtomicU64>>,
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
                if let Some(seen) = &activity {
                    seen.store(unix_ms_now(), Ordering::Relaxed);
                }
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
    for stem in ["apply_patch", "note", "bg"] {
        ensure_shim_link(&dir, exe, stem)?;
    }
    Some(dir)
}

fn ensure_shim_link(dir: &Path, exe: &Path, stem: &str) -> Option<()> {
    let link = dir.join(if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    });
    #[cfg(unix)]
    {
        if std::fs::read_link(&link).is_ok_and(|target| target == exe) {
            return Some(());
        }
        let staging = dir.join(format!(".{stem}-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(exe, &staging).ok()?;
        if std::fs::rename(&staging, &link).is_err() {
            let _ = std::fs::remove_file(&staging);
            return None;
        }
    }
    #[cfg(windows)]
    {
        if shim_link_is_current(&link, exe) {
            return Some(());
        }
        let staging = dir.join(format!(".{stem}-{}.exe", uuid::Uuid::new_v4()));
        if std::fs::hard_link(exe, &staging).is_err() && std::fs::copy(exe, &staging).is_err() {
            let _ = std::fs::remove_file(&staging);
            return None;
        }
        if std::fs::rename(&staging, &link).is_err() {
            let _ = std::fs::remove_file(&staging);
            return None;
        }
    }
    Some(())
}

#[cfg(windows)]
fn shim_link_is_current(link: &Path, exe: &Path) -> bool {
    match (std::fs::metadata(link), std::fs::metadata(exe)) {
        (Ok(l), Ok(e)) => l.is_file() && l.len() == e.len(),
        _ => false,
    }
}

fn prepend_path_entry(env: &mut Vec<(String, String)>, dir: &Path) {
    prepend_path_entry_with(env, &native_path_string(dir), PATH_LIST_SEPARATOR);
}

fn prepend_path_entry_with(env: &mut Vec<(String, String)>, entry: &str, separator: char) {
    if let Some((_, path_val)) = env.iter_mut().find(|(k, _)| k == "PATH") {
        *path_val = format!("{entry}{separator}{path_val}");
    } else {
        env.push(("PATH".into(), entry.to_string()));
    }
}

fn is_windows_apps_path_entry(entry: &str) -> bool {
    let trimmed = entry.trim().trim_matches('"');
    let normalized = trimmed
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    normalized.ends_with(r"\microsoft\windowsapps")
}

pub fn demote_windows_apps_path_entries(path_val: &str, separator: char) -> String {
    let mut normal = Vec::new();
    let mut demoted = Vec::new();
    for segment in path_val.split(separator) {
        if segment.is_empty() {
            continue;
        }
        if is_windows_apps_path_entry(segment) {
            demoted.push(segment);
        } else {
            normal.push(segment);
        }
    }
    if demoted.is_empty() {
        return path_val.to_string();
    }
    normal.extend(demoted);
    normal.join(&separator.to_string())
}

pub fn windows_apps_precedes_native_in_path(path_val: &str, separator: char) -> bool {
    let mut saw_windows_apps = false;
    for segment in path_val.split(separator) {
        if segment.is_empty() {
            continue;
        }
        if is_windows_apps_path_entry(segment) {
            saw_windows_apps = true;
        } else if saw_windows_apps {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn demote_windows_apps_in_env(env: &mut [(String, String)]) {
    for (k, val) in env.iter_mut() {
        if k.eq_ignore_ascii_case("PATH") {
            *val = demote_windows_apps_path_entries(val, PATH_LIST_SEPARATOR);
        }
    }
}

fn windows_env_allowlist() -> &'static [&'static str] {
    if cfg!(windows) {
        WINDOWS_ENV_ALLOWLIST
    } else {
        &[]
    }
}

pub(crate) fn strip_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest.to_string();
        }
    }
    raw.to_string()
}

pub fn native_path_string(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        strip_verbatim_prefix(&text)
    } else {
        text
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellKind {
    PosixSh,
    CmdExe,
}

impl ShellKind {
    fn label(self) -> &'static str {
        match self {
            Self::PosixSh => "posix_sh",
            Self::CmdExe => "cmd",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedShell {
    pub(crate) kind: ShellKind,
    pub(crate) path: String,
    pub(crate) explicit: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct WindowsShellEnv {
    pub(crate) aether_shell: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) system_root: Option<String>,
    pub(crate) program_files: Vec<String>,
    pub(crate) local_app_data: Option<String>,
    pub(crate) comspec: Option<String>,
}

impl WindowsShellEnv {
    fn from_process_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let mut program_files: Vec<String> = Vec::new();
        for name in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(value) = var(name) {
                if !program_files.contains(&value) {
                    program_files.push(value);
                }
            }
        }
        Self {
            aether_shell: var(SHELL_OVERRIDE_VAR),
            path: var("PATH"),
            system_root: var("SystemRoot"),
            program_files,
            local_app_data: var("LOCALAPPDATA"),
            comspec: var("ComSpec"),
        }
    }
}

fn win_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\\' | b'/') && matches!(bytes[1], b'\\' | b'/') {
        return true;
    }
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn win_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn win_join(dir: &str, name: &str) -> String {
    format!("{}\\{name}", dir.trim_end_matches(['\\', '/']))
}

fn win_norm(path: &str) -> String {
    path.replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn win_file_stem(path: &str) -> String {
    let base = win_basename(path).to_ascii_lowercase();
    match base.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => base,
    }
}

fn explicit_windows_shell(
    raw: &str,
    exists: &dyn Fn(&str) -> bool,
) -> Result<ResolvedShell, String> {
    if !win_is_absolute(raw) {
        return Err(format!(
            "{SHELL_OVERRIDE_VAR} must be an absolute path to sh.exe, bash.exe or cmd.exe: {raw}"
        ));
    }
    let kind = match win_file_stem(raw).as_str() {
        "sh" | "bash" => ShellKind::PosixSh,
        "cmd" => ShellKind::CmdExe,
        other => {
            return Err(format!(
                "{SHELL_OVERRIDE_VAR} names unsupported shell `{other}`; use sh.exe, bash.exe or cmd.exe (PowerShell is not supported)"
            ));
        }
    };
    if !exists(raw) {
        return Err(format!("{SHELL_OVERRIDE_VAR} points to a missing file: {raw}"));
    }
    Ok(ResolvedShell {
        kind,
        path: raw.to_string(),
        explicit: true,
    })
}

pub(crate) fn resolve_windows_shell(
    env: &WindowsShellEnv,
    exists: &dyn Fn(&str) -> bool,
) -> Result<ResolvedShell, String> {
    if let Some(raw) = env.aether_shell.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return explicit_windows_shell(raw.trim_matches('"'), exists);
    }
    let system32 = env
        .system_root
        .as_deref()
        .map(|root| win_norm(&win_join(root, "System32")));
    if let Some(path_var) = env.path.as_deref() {
        for dir in path_var.split(';') {
            let dir = dir.trim().trim_matches('"');
            if dir.is_empty() || !win_is_absolute(dir) {
                continue;
            }
            let norm = win_norm(dir);
            if system32.as_deref() == Some(norm.as_str())
                || norm.ends_with("\\windows\\system32")
            {
                continue;
            }
            let candidate = win_join(dir, "sh.exe");
            if exists(&candidate) {
                return Ok(ResolvedShell {
                    kind: ShellKind::PosixSh,
                    path: candidate,
                    explicit: false,
                });
            }
        }
    }
    let mut git_roots: Vec<String> = env
        .program_files
        .iter()
        .map(|pf| win_join(pf, "Git"))
        .collect();
    if let Some(local) = env.local_app_data.as_deref() {
        git_roots.push(win_join(&win_join(local, "Programs"), "Git"));
    }
    for root in &git_roots {
        for rel in ["bin\\sh.exe", "usr\\bin\\sh.exe"] {
            let candidate = win_join(root, rel);
            if exists(&candidate) {
                return Ok(ResolvedShell {
                    kind: ShellKind::PosixSh,
                    path: candidate,
                    explicit: false,
                });
            }
        }
    }
    let cmd_path = env
        .comspec
        .as_deref()
        .filter(|c| win_is_absolute(c) && exists(c))
        .unwrap_or("cmd.exe")
        .to_string();
    Ok(ResolvedShell {
        kind: ShellKind::CmdExe,
        path: cmd_path,
        explicit: false,
    })
}

pub(crate) fn resolve_host_shell() -> Result<ResolvedShell, String> {
    if cfg!(windows) {
        resolve_windows_shell(&WindowsShellEnv::from_process_env(), &|p| {
            Path::new(p).is_file()
        })
    } else {
        Ok(ResolvedShell {
            kind: ShellKind::PosixSh,
            path: POSIX_SHELL_PATH.to_string(),
            explicit: false,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostShellProbe {
    pub kind: &'static str,
    pub path: Option<String>,
    pub readonly_supported: bool,
}

fn probe_from(resolved: Result<ResolvedShell, String>, host_has_shell: bool) -> HostShellProbe {
    match resolved {
        Ok(shell) if host_has_shell => HostShellProbe {
            kind: shell.kind.label(),
            readonly_supported: shell.kind == ShellKind::PosixSh,
            path: Some(shell.path),
        },
        _ => HostShellProbe {
            kind: "unavailable",
            path: None,
            readonly_supported: false,
        },
    }
}

pub fn probe_host_shell() -> HostShellProbe {
    let resolved = resolve_host_shell();
    let host_has_shell = cfg!(windows) || Path::new(POSIX_SHELL_PATH).exists();
    probe_from(resolved, host_has_shell)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArgStyle {
    Plain,
    PosixSh,
    CmdExe,
}

pub(crate) fn arg_style_for_program(program: &str) -> ArgStyle {
    match win_file_stem(program).as_str() {
        "sh" | "bash" => ArgStyle::PosixSh,
        "cmd" => ArgStyle::CmdExe,
        _ => ArgStyle::Plain,
    }
}

pub(crate) fn quote_msvcrt_always(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            other => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(other);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

pub(crate) fn windows_raw_args(program: &str, args: &[String]) -> Option<Vec<String>> {
    match arg_style_for_program(program) {
        ArgStyle::Plain => None,
        ArgStyle::PosixSh => Some(args.iter().map(|a| quote_msvcrt_always(a)).collect()),
        ArgStyle::CmdExe => Some(args.to_vec()),
    }
}

fn windows_command_line_units(program: &str, args: &[String]) -> usize {
    let rendered: Vec<String> = match windows_raw_args(program, args) {
        Some(raw) => raw,
        None => args.iter().map(|a| quote_msvcrt_always(a)).collect(),
    };
    let program_units = program.encode_utf16().count() + 2;
    rendered
        .iter()
        .map(|a| a.encode_utf16().count() + 1)
        .sum::<usize>()
        + program_units
}

pub(crate) fn validate_windows_command(
    program: &str,
    args: &[String],
    cmd: &str,
) -> Result<(), String> {
    if cmd.contains('\0') {
        return Err("command contains a NUL byte, which Windows cannot pass to a process; hint: remove it or move the data into a file".into());
    }
    if arg_style_for_program(program) == ArgStyle::PosixSh
        && cmd.encode_utf16().count() >= WINDOWS_COMMAND_LINE_MAX
    {
        return Err(format!(
            "command is {} characters, over the Windows environment value limit of {WINDOWS_COMMAND_LINE_MAX}; hint: write the script to a file in the workspace and run that file, or split the command",
            cmd.encode_utf16().count()
        ));
    }
    if arg_style_for_program(program) == ArgStyle::CmdExe
        && cmd.encode_utf16().count() > CMD_EXE_COMMAND_MAX
    {
        return Err(format!(
            "command is {} characters, over the cmd.exe limit of {CMD_EXE_COMMAND_MAX}; hint: write it to a script file in the workspace and run that file",
            cmd.encode_utf16().count()
        ));
    }
    let units = windows_command_line_units(program, args);
    if units >= WINDOWS_COMMAND_LINE_MAX {
        return Err(format!(
            "command line is {units} characters, over the Windows limit of {WINDOWS_COMMAND_LINE_MAX}; hint: write the script to a file in the workspace and run that file, or split the command"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellInvocation {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) note: Option<&'static str>,
}

pub(crate) fn invocation_for(
    shell: &ResolvedShell,
    cmd: &str,
    policy: Option<SandboxPolicy>,
    windows_limits: bool,
) -> Result<ShellInvocation, ShellError> {
    if shell.kind == ShellKind::CmdExe && policy == Some(SandboxPolicy::ReadOnly) {
        return Err(ShellError::Policy(PolicyError::ReadOnlyViolation(
            CMD_READONLY_REFUSAL.to_string(),
        )));
    }
    let (args, env) = match shell.kind {
        ShellKind::PosixSh if windows_limits => (
            vec!["-c".to_string(), SH_COMMAND_EVAL_SCRIPT.to_string()],
            vec![(SH_COMMAND_ENV_VAR.to_string(), cmd.to_string())],
        ),
        ShellKind::PosixSh => (vec!["-c".to_string(), cmd.to_string()], Vec::new()),
        ShellKind::CmdExe => (
            vec![
                "/D".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                format!("\"{cmd}\""),
            ],
            Vec::new(),
        ),
    };
    if windows_limits {
        validate_windows_command(&shell.path, &args, cmd).map_err(|reason| {
            ShellError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                reason,
            ))
        })?;
    }
    let note = (shell.kind == ShellKind::CmdExe && !shell.explicit).then_some(CMD_FALLBACK_NOTE);
    Ok(ShellInvocation {
        program: shell.path.clone(),
        args,
        env,
        note,
    })
}

pub(crate) fn shell_invocation(
    cmd: &str,
    policy: Option<SandboxPolicy>,
) -> Result<ShellInvocation, ShellError> {
    let shell = resolve_host_shell().map_err(|reason| {
        ShellError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            reason,
        ))
    })?;
    invocation_for(&shell, cmd, policy, cfg!(windows))
}

#[cfg(unix)]
fn session_tmp_pid_is_dead(pid: libc::pid_t) -> bool {
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(unix)]
fn parse_session_tmp_pid(name: &str) -> Option<libc::pid_t> {
    let rest = name.strip_prefix(SESSION_TMP_PREFIX)?;
    let (pid, token) = rest.split_once('-')?;
    if token.len() != 8 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    pid.parse::<libc::pid_t>().ok().filter(|p| *p > 0)
}

#[cfg(unix)]
fn sweep_stale_session_tmps(base: &Path, own_pid: libc::pid_t) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let euid = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(parse_session_tmp_pid) else {
            continue;
        };
        if pid == own_pid || !session_tmp_pid_is_dead(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() && meta.uid() == euid {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(unix)]
fn create_session_tmp(base: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let pid = std::process::id();
    sweep_stale_session_tmps(base, pid as libc::pid_t);
    let euid = unsafe { libc::geteuid() };
    for _ in 0..4 {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let dir = base.join(format!("{SESSION_TMP_PREFIX}{pid}-{}", &token[..8]));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let vetted = std::fs::symlink_metadata(&dir)
                    .ok()
                    .filter(|m| m.file_type().is_dir() && m.uid() == euid)
                    .and_then(|_| {
                        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()
                    })
                    .and_then(|()| dir.canonicalize().ok());
                if vetted.is_none() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                return vetted;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
static SESSION_TMP_CLEANUP: OnceLock<PathBuf> = OnceLock::new();

#[cfg(unix)]
extern "C" fn remove_session_tmp_at_exit() {
    if let Some(dir) = SESSION_TMP_CLEANUP.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(unix)]
fn ensure_session_tmp() -> Option<PathBuf> {
    static SESSION_TMP: OnceLock<Option<PathBuf>> = OnceLock::new();
    SESSION_TMP
        .get_or_init(|| {
            let dir = create_session_tmp(&std::env::temp_dir())?;
            if SESSION_TMP_CLEANUP.set(dir.clone()).is_ok() {
                let _ = unsafe { libc::atexit(remove_session_tmp_at_exit) };
            }
            Some(dir)
        })
        .clone()
}

#[cfg(not(unix))]
fn ensure_session_tmp() -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn write_ro_mktemp_shim(shim_dir: &Path) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let dir = shim_dir.join("ro");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    let target = dir.join("mktemp");
    let current = std::fs::symlink_metadata(&target).ok();
    let up_to_date = current
        .as_ref()
        .is_some_and(|m| m.file_type().is_file() && m.permissions().mode() & 0o777 == 0o755)
        && std::fs::read(&target).is_ok_and(|bytes| bytes == RO_MKTEMP_SHIM.as_bytes());
    if up_to_date {
        return Some(dir);
    }
    let staging = dir.join(format!(".mktemp-{}", uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&staging)
        .and_then(|mut f| f.write_all(RO_MKTEMP_SHIM.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| std::fs::rename(&staging, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&staging);
        return None;
    }
    Some(dir)
}

#[cfg(unix)]
fn ensure_ro_shim_dir() -> Option<PathBuf> {
    static RO_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    RO_DIR
        .get_or_init(|| write_ro_mktemp_shim(&ensure_apply_patch_shim()?))
        .clone()
}

#[cfg(not(unix))]
fn ensure_ro_shim_dir() -> Option<PathBuf> {
    None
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
        #[cfg(windows)]
        {
            let shim = first.join("apply_patch.exe");
            assert!(shim.is_file());
            assert_eq!(
                std::fs::metadata(&shim).unwrap().len(),
                std::fs::metadata(&exe).unwrap().len()
            );
            assert_eq!(shim_dir_for_exe(base.path(), &exe).unwrap(), first);
        }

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

    #[cfg(unix)]
    #[test]
    fn session_tmp_is_private_owned_canonical_and_sweeps_only_dead_siblings() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "keep").unwrap();

        let dead_pid = 2_000_000_000u32;
        let stale = base.path().join(format!("aether-tmp-{dead_pid}-deadbeef"));
        std::fs::create_dir_all(stale.join("nested")).unwrap();
        std::fs::write(stale.join("nested/f"), "x").unwrap();
        let live_parent = base
            .path()
            .join(format!("aether-tmp-{}-cafef00d", unsafe { libc::getppid() }));
        std::fs::create_dir_all(&live_parent).unwrap();
        let malformed = base.path().join("aether-tmp-notapid-deadbeef");
        std::fs::create_dir_all(&malformed).unwrap();
        let short_token = base.path().join(format!("aether-tmp-{dead_pid}-beef"));
        std::fs::create_dir_all(&short_token).unwrap();
        let unrelated = base.path().join("other-dir");
        std::fs::create_dir_all(&unrelated).unwrap();
        let symlinked = base.path().join(format!("aether-tmp-{dead_pid}-0badc0de"));
        std::os::unix::fs::symlink(outside.path(), &symlinked).unwrap();

        let dir = create_session_tmp(base.path()).unwrap();
        assert!(dir.is_absolute());
        assert_eq!(dir, dir.canonicalize().unwrap());
        assert_eq!(dir.parent().unwrap(), base.path().canonicalize().unwrap());
        let name = dir.file_name().unwrap().to_str().unwrap().to_string();
        let rest = name.strip_prefix("aether-tmp-").unwrap();
        let (pid, token) = rest.split_once('-').unwrap();
        assert_eq!(pid, std::process::id().to_string());
        assert_eq!(token.len(), 8);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "{name}");
        let meta = std::fs::metadata(&dir).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(meta.uid(), unsafe { libc::geteuid() });

        assert!(!stale.exists(), "dead-pid sibling must be swept");
        assert!(live_parent.exists(), "live-pid sibling must survive");
        assert!(malformed.exists());
        assert!(short_token.exists());
        assert!(unrelated.exists());
        assert!(symlinked.symlink_metadata().is_ok(), "symlink named like a stale dir is not followed");
        assert!(outside.path().join("keep.txt").exists());

        let second = create_session_tmp(base.path()).unwrap();
        assert_ne!(second, dir);
        assert!(dir.exists() && second.exists());
    }

    #[cfg(unix)]
    #[test]
    fn session_tmp_refuses_missing_base_and_live_singleton_is_stable() {
        let base = tempdir().unwrap();
        assert!(create_session_tmp(&base.path().join("absent/deeper")).is_none());
        let first = ensure_session_tmp();
        let second = ensure_session_tmp();
        assert_eq!(first, second);
        let dir = first.expect("session tmp must be creatable in the system temp dir");
        assert!(dir.is_dir());
        assert!(SESSION_TMP_CLEANUP.get().is_some_and(|p| *p == dir));
    }

    #[cfg(unix)]
    #[test]
    fn session_tmp_singleton_is_a_real_canonical_directory() {
        let dir = ensure_session_tmp().expect("session tmp must be creatable");
        let meta = std::fs::symlink_metadata(&dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(dir.canonicalize().unwrap(), dir);
    }

    fn outcome_with(
        stderr: &str,
        exit_code: i32,
        ro_seatbelt: bool,
        reaped_background: u32,
    ) -> ShellOutcome {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        format_shell_outcome(
            "cat <<EOF",
            Vec::new(),
            false,
            stderr.as_bytes().to_vec(),
            false,
            exit_code,
            reaped_background,
            ro_seatbelt,
            &blobs,
            Instant::now(),
        )
    }

    #[test]
    fn heredoc_hint_is_appended_once_only_for_readonly_seatbelt_heredoc_failures() {
        let failure = "sh: cannot create temp file for here document: Operation not permitted";
        let hinted = outcome_with(failure, 1, true, 0);
        assert_eq!(hinted.output.matches(HEREDOC_HINT).count(), 1, "{}", hinted.output);
        assert!(hinted.output.ends_with(HEREDOC_HINT), "{}", hinted.output);
        assert_eq!(
            HEREDOC_HINT,
            "[hint: macOS /bin/sh heredocs ignore TMPDIR; use zsh -fc '...' or printf ... | cmd]"
        );

        assert!(!outcome_with(failure, 1, false, 0).output.contains("[hint:"));
        assert!(!outcome_with("sh: other failure", 1, true, 0).output.contains("[hint:"));
        assert!(!outcome_with("", 0, true, 0).output.contains("[hint:"));

        let with_reap = outcome_with(failure, 1, true, 2);
        let hint_at = with_reap.output.find(HEREDOC_HINT).unwrap();
        let reap_at = with_reap.output.find("[reaped:").unwrap();
        assert!(hint_at < reap_at, "{}", with_reap.output);
    }

    #[cfg(unix)]
    #[test]
    fn session_tmp_pid_parser_requires_exact_shape() {
        assert_eq!(parse_session_tmp_pid("aether-tmp-123-deadbeef"), Some(123));
        assert_eq!(parse_session_tmp_pid("aether-tmp-0-deadbeef"), None);
        assert_eq!(parse_session_tmp_pid("aether-tmp--5-deadbeef"), None);
        assert_eq!(parse_session_tmp_pid("aether-tmp-12-deadbee"), None);
        assert_eq!(parse_session_tmp_pid("aether-tmp-12-deadbeeg"), None);
        assert_eq!(parse_session_tmp_pid("aether-tmp-12-deadbeef9"), None);
        assert_eq!(parse_session_tmp_pid("aether-red-bin-12-deadbeef"), None);
        assert_eq!(parse_session_tmp_pid("aether-tmp-x-deadbeef"), None);
    }

    #[cfg(unix)]
    #[test]
    fn ro_mktemp_shim_is_executable_idempotent_and_self_healing() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempdir().unwrap();
        let ro = write_ro_mktemp_shim(base.path()).unwrap();
        assert_eq!(ro, base.path().join("ro"));
        assert_eq!(
            std::fs::metadata(&ro).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let shim = ro.join("mktemp");
        let meta = std::fs::symlink_metadata(&shim).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_to_string(&shim).unwrap(), RO_MKTEMP_SHIM);

        assert_eq!(write_ro_mktemp_shim(base.path()).unwrap(), ro);
        let entries = || std::fs::read_dir(&ro).unwrap().count();
        assert_eq!(entries(), 1);

        std::fs::write(&shim, "#!/bin/sh\necho tampered\n").unwrap();
        assert_eq!(write_ro_mktemp_shim(base.path()).unwrap(), ro);
        assert_eq!(std::fs::read_to_string(&shim).unwrap(), RO_MKTEMP_SHIM);
        assert_eq!(entries(), 1);
    }

    #[cfg(unix)]
    fn run_ro_shim(shim: &Path, tmpdir: &str, cwd: &Path, args: &[&str]) -> (bool, String) {
        let out = std::process::Command::new("/bin/sh")
            .arg(shim)
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("TMPDIR", tmpdir)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn ro_mktemp_shim_redirects_bare_calls_and_delegates_explicit_ones() {
        let base = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let other = tempdir().unwrap();
        let cwd = tempdir().unwrap();
        let ro = write_ro_mktemp_shim(base.path()).unwrap();
        let shim = ro.join("mktemp");
        let scratch_str = scratch.path().to_str().unwrap();
        let in_scratch = |p: &str| Path::new(p).starts_with(scratch.path());

        for args in [&[][..], &["-d"], &["-u"], &["-q"], &["-d", "-q"], &["-dq"]] {
            let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), args);
            assert!(ok, "{args:?}");
            assert!(in_scratch(&path), "{args:?} -> {path}");
        }
        let (_, dir_path) = run_ro_shim(&shim, scratch_str, cwd.path(), &["-d"]);
        assert!(Path::new(&dir_path).is_dir());

        let explicit = format!("{}/explicit.XXXXXX", other.path().display());
        let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), &[&explicit]);
        assert!(ok);
        assert!(Path::new(&path).starts_with(other.path()), "{path}");

        let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), &["rel.XXXXXX"]);
        assert!(ok);
        assert!(!in_scratch(&path), "relative template must stay verbatim: {path}");
        assert!(cwd.path().read_dir().unwrap().count() == 1);

        let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), &["--", "dashed.XXXXXX"]);
        assert!(ok);
        assert!(!in_scratch(&path), "{path}");

        let other_str = other.path().to_str().unwrap();
        for args in [
            vec!["-p", other_str],
            vec!["-d", "-p", other_str],
            vec!["-dp", other_str],
            vec!["--tmpdir"],
        ] {
            let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), &args);
            assert!(ok, "{args:?}");
            let expect = if args == ["--tmpdir"] { scratch.path() } else { other.path() };
            assert!(Path::new(&path).starts_with(expect), "{args:?} -> {path}");
        }
        let tmpdir_eq = format!("--tmpdir={other_str}");
        let (ok, path) = run_ro_shim(&shim, scratch_str, cwd.path(), &[&tmpdir_eq]);
        assert!(ok);
        assert!(Path::new(&path).starts_with(other.path()), "{path}");

        let (ok, path) = run_ro_shim(&shim, "", cwd.path(), &["-u"]);
        assert!(ok);
        assert!(!in_scratch(&path), "{path}");
    }

    fn win_files(files: &[&str]) -> impl Fn(&str) -> bool {
        let owned: Vec<String> = files.iter().map(|f| f.to_ascii_lowercase()).collect();
        move |p: &str| owned.contains(&p.to_ascii_lowercase())
    }

    fn win_env() -> WindowsShellEnv {
        WindowsShellEnv {
            aether_shell: None,
            path: Some(r"C:\Windows\System32;C:\Windows;C:\Tools\bin".into()),
            system_root: Some(r"C:\Windows".into()),
            program_files: vec![r"C:\Program Files".into(), r"C:\Program Files (x86)".into()],
            local_app_data: Some(r"C:\Users\dev\AppData\Local".into()),
            comspec: Some(r"C:\Windows\System32\cmd.exe".into()),
        }
    }

    #[test]
    fn windows_shell_override_maps_kinds_and_rejects_everything_else() {
        let exists = win_files(&[
            r"C:\Git\usr\bin\bash.exe",
            r"C:\Git\bin\sh.exe",
            r"C:\Windows\System32\cmd.exe",
            r"C:\ps\pwsh.exe",
            r"C:\ps\powershell.exe",
            r"C:\Tools\bin\sh.exe",
        ]);
        let with = |raw: &str| {
            let mut env = win_env();
            env.aether_shell = Some(raw.to_string());
            resolve_windows_shell(&env, &exists)
        };
        let bash = with(r"C:\Git\usr\bin\bash.exe").unwrap();
        assert_eq!((bash.kind, bash.explicit), (ShellKind::PosixSh, true));
        assert_eq!(bash.path, r"C:\Git\usr\bin\bash.exe");
        assert_eq!(with(r"C:\Git\bin\SH.EXE").unwrap().kind, ShellKind::PosixSh);
        let cmd = with(r"C:\Windows\System32\cmd.exe").unwrap();
        assert_eq!((cmd.kind, cmd.explicit), (ShellKind::CmdExe, true));
        assert_eq!(with(r#""C:\Git\bin\sh.exe""#).unwrap().path, r"C:\Git\bin\sh.exe");

        for ps in [r"C:\ps\pwsh.exe", r"C:\ps\powershell.exe"] {
            let err = with(ps).unwrap_err();
            assert!(err.contains("unsupported shell") && err.contains("PowerShell"), "{err}");
        }
        let relative = with("sh.exe").unwrap_err();
        assert!(relative.contains("absolute"), "{relative}");
        let missing = with(r"C:\Nowhere\sh.exe").unwrap_err();
        assert!(missing.contains("missing file"), "{missing}");
    }

    #[test]
    fn windows_shell_path_search_skips_system32_relative_and_quoted_junk() {
        let mut env = win_env();
        env.path = Some(
            r#"C:\Windows\System32;.;relative\bin;;"C:\Tools\bin";C:\Later"#.to_string(),
        );
        let exists = win_files(&[
            r"C:\Windows\System32\sh.exe",
            r"relative\bin\sh.exe",
            r".\sh.exe",
            r"C:\Tools\bin\sh.exe",
            r"C:\Later\sh.exe",
        ]);
        let got = resolve_windows_shell(&env, &exists).unwrap();
        assert_eq!(got.path, r"C:\Tools\bin\sh.exe");
        assert_eq!((got.kind, got.explicit), (ShellKind::PosixSh, false));

        let only_stub = win_files(&[r"C:\Windows\System32\sh.exe", r"c:\windows\system32\sh.exe"]);
        let got = resolve_windows_shell(&env, &only_stub).unwrap();
        assert_eq!(got.kind, ShellKind::CmdExe);

        env.system_root = None;
        env.path = Some(r"C:\WINDOWS\system32;C:\WINDOWS\System32\".to_string());
        let got = resolve_windows_shell(&env, &only_stub).unwrap();
        assert_eq!(got.kind, ShellKind::CmdExe);
    }

    #[test]
    fn windows_shell_falls_back_to_git_defaults_then_cmd() {
        let mut env = win_env();
        env.path = Some(r"C:\Windows\System32".into());

        let both = win_files(&[
            r"C:\Program Files\Git\bin\sh.exe",
            r"C:\Program Files\Git\usr\bin\sh.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, &both).unwrap().path,
            r"C:\Program Files\Git\bin\sh.exe"
        );
        let usr_only = win_files(&[r"C:\Program Files\Git\usr\bin\sh.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, &usr_only).unwrap().path,
            r"C:\Program Files\Git\usr\bin\sh.exe"
        );
        let x86 = win_files(&[r"C:\Program Files (x86)\Git\bin\sh.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, &x86).unwrap().path,
            r"C:\Program Files (x86)\Git\bin\sh.exe"
        );
        let local = win_files(&[r"C:\Users\dev\AppData\Local\Programs\Git\bin\sh.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, &local).unwrap().path,
            r"C:\Users\dev\AppData\Local\Programs\Git\bin\sh.exe"
        );

        let none = win_files(&[r"C:\Windows\System32\cmd.exe"]);
        let cmd = resolve_windows_shell(&env, &none).unwrap();
        assert_eq!(
            cmd,
            ResolvedShell {
                kind: ShellKind::CmdExe,
                path: r"C:\Windows\System32\cmd.exe".into(),
                explicit: false,
            }
        );
        env.comspec = None;
        assert_eq!(resolve_windows_shell(&env, &none).unwrap().path, "cmd.exe");
        env.comspec = Some("cmd.exe".into());
        assert_eq!(resolve_windows_shell(&env, &none).unwrap().path, "cmd.exe");
    }

    fn posix(path: &str) -> ResolvedShell {
        ResolvedShell {
            kind: ShellKind::PosixSh,
            path: path.into(),
            explicit: false,
        }
    }

    fn cmd_shell(explicit: bool) -> ResolvedShell {
        ResolvedShell {
            kind: ShellKind::CmdExe,
            path: r"C:\Windows\System32\cmd.exe".into(),
            explicit,
        }
    }

    #[test]
    fn invocation_posix_is_dash_c_and_cmd_uses_d_s_c_quoted_entry() {
        let sh = invocation_for(&posix("/bin/sh"), "echo hi", Some(SandboxPolicy::ReadOnly), false)
            .unwrap();
        assert_eq!(sh.program, "/bin/sh");
        assert_eq!(sh.args, ["-c", "echo hi"]);
        assert_eq!(sh.note, None);

        let cmd = invocation_for(
            &cmd_shell(false),
            r#"echo "a b" & dir"#,
            Some(SandboxPolicy::WorkspaceWrite),
            true,
        )
        .unwrap();
        assert_eq!(cmd.program, r"C:\Windows\System32\cmd.exe");
        assert_eq!(cmd.args, ["/D", "/S", "/C", r#""echo "a b" & dir""#]);
        assert_eq!(cmd.note, Some(CMD_FALLBACK_NOTE));
        assert!(CMD_FALLBACK_NOTE.contains("POSIX sh not found"));
        assert!(!CMD_FALLBACK_NOTE.contains('\n'));

        let full = invocation_for(&cmd_shell(false), "dir", Some(SandboxPolicy::FullAccess), true)
            .unwrap();
        assert_eq!(full.note, Some(CMD_FALLBACK_NOTE));
        let hook = invocation_for(&cmd_shell(false), "dir", None, true).unwrap();
        assert_eq!(hook.args[3], "\"dir\"");
        let chosen = invocation_for(&cmd_shell(true), "dir", Some(SandboxPolicy::FullAccess), true)
            .unwrap();
        assert_eq!(chosen.note, None);
    }

    #[test]
    fn invocation_refuses_read_only_on_cmd_and_never_fakes_it() {
        for explicit in [false, true] {
            let err = invocation_for(&cmd_shell(explicit), "dir", Some(SandboxPolicy::ReadOnly), true)
                .unwrap_err();
            assert!(
                matches!(&err, ShellError::Policy(PolicyError::ReadOnlyViolation(m)) if m.contains("cmd.exe") && m.contains("AETHER_SHELL")),
                "{err:?}"
            );
        }
        assert!(invocation_for(&posix(r"C:\Git\bin\sh.exe"), "dir", Some(SandboxPolicy::ReadOnly), true).is_ok());
    }

    #[test]
    fn invocation_rejects_nul_and_oversized_commands_only_under_windows_limits() {
        let sh = posix(r"C:\Git\bin\sh.exe");
        let nul = invocation_for(&sh, "echo a\0b", None, true).unwrap_err();
        assert!(matches!(&nul, ShellError::Io(e) if e.to_string().contains("NUL byte") && e.to_string().contains("hint")), "{nul:?}");

        let huge = "x".repeat(40_000);
        let err = invocation_for(&sh, &huge, None, true).unwrap_err();
        assert!(matches!(&err, ShellError::Io(e) if e.to_string().contains("32767") && e.to_string().contains("hint")), "{err:?}");

        let near = "x".repeat(32_700);
        assert!(invocation_for(&sh, &near, None, true).is_ok());
        let heavy_quoting = "\"".repeat(20_000);
        assert!(invocation_for(&sh, &heavy_quoting, None, true).is_ok());
        let at_env_limit = "x".repeat(32_767);
        assert!(invocation_for(&sh, &at_env_limit, None, true).is_err());

        let cmd_long = "y".repeat(9_000);
        let err = invocation_for(&cmd_shell(true), &cmd_long, None, true).unwrap_err();
        assert!(matches!(&err, ShellError::Io(e) if e.to_string().contains("8191")), "{err:?}");
        assert!(invocation_for(&sh, &cmd_long, None, true).is_ok());

        assert!(invocation_for(&sh, &huge, None, false).is_ok());
        assert!(invocation_for(&sh, "echo a\0b", None, false).is_ok());

        let units = "한".repeat(10_000);
        assert!(invocation_for(&sh, &units, None, true).is_ok());
        let astral = "😀".repeat(16_400);
        assert!(invocation_for(&sh, &astral, None, true).is_err());
    }

    fn parse_msvcrt_arg(quoted: &str) -> String {
        let chars: Vec<char> = quoted.chars().collect();
        assert_eq!(chars.first(), Some(&'"'), "{quoted}");
        let mut out = String::new();
        let mut i = 1;
        loop {
            let mut backslashes = 0;
            while chars.get(i) == Some(&'\\') {
                backslashes += 1;
                i += 1;
            }
            match chars.get(i) {
                Some('"') if backslashes % 2 == 1 => {
                    out.extend(std::iter::repeat_n('\\', backslashes / 2));
                    out.push('"');
                    i += 1;
                }
                Some('"') => {
                    out.extend(std::iter::repeat_n('\\', backslashes / 2));
                    assert_eq!(i + 1, chars.len(), "stray text after closing quote: {quoted}");
                    return out;
                }
                Some(&c) => {
                    out.extend(std::iter::repeat_n('\\', backslashes));
                    out.push(c);
                    i += 1;
                }
                None => panic!("unterminated quoted arg: {quoted}"),
            }
        }
    }

    #[test]
    fn msvcrt_always_quote_escaper_round_trips_hostile_arguments() {
        assert_eq!(quote_msvcrt_always("abc"), "\"abc\"");
        assert_eq!(quote_msvcrt_always(""), "\"\"");
        assert_eq!(quote_msvcrt_always("a b"), "\"a b\"");
        assert_eq!(quote_msvcrt_always("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_msvcrt_always("a\\b"), "\"a\\b\"");
        assert_eq!(quote_msvcrt_always("a\\\"b"), "\"a\\\\\\\"b\"");
        assert_eq!(quote_msvcrt_always("C:\\dir\\"), "\"C:\\dir\\\\\"");
        assert_eq!(quote_msvcrt_always("*@%"), "\"*@%\"");
        for raw in [
            "echo \"quoted\" and \\back\\slash",
            "trailing backslashes\\\\",
            "\\\\\"",
            "glob * ? [a-z] @file %PATH% ^ & | < >",
            "line1\nline2\r\nline3",
            "한국어 \"인용\" 테스트\\",
            "",
            " ",
            "\"",
            "\\",
            "\\\\server\\share\\x y",
        ] {
            let quoted = quote_msvcrt_always(raw);
            assert_eq!(parse_msvcrt_arg(&quoted), raw, "{quoted}");
        }
    }

    #[test]
    fn windows_arg_style_follows_program_stem_and_raw_args_match() {
        assert_eq!(arg_style_for_program(r"C:\Git\bin\SH.EXE"), ArgStyle::PosixSh);
        assert_eq!(arg_style_for_program("/bin/sh"), ArgStyle::PosixSh);
        assert_eq!(arg_style_for_program(r"C:\Git\usr\bin\bash.exe"), ArgStyle::PosixSh);
        assert_eq!(arg_style_for_program(r"C:\WINDOWS\system32\CMD.EXE"), ArgStyle::CmdExe);
        assert_eq!(arg_style_for_program("cmd"), ArgStyle::CmdExe);
        assert_eq!(arg_style_for_program(r"C:\bin\claude.exe"), ArgStyle::Plain);
        assert_eq!(arg_style_for_program("shell.exe"), ArgStyle::Plain);

        let args = vec!["-c".to_string(), "echo \"x\" *".to_string()];
        assert_eq!(
            windows_raw_args(r"C:\Git\bin\sh.exe", &args).unwrap(),
            ["\"-c\"", "\"echo \\\"x\\\" *\""]
        );
        let cmd_args = vec!["/D".into(), "/S".into(), "/C".into(), "\"dir\"".into()];
        assert_eq!(windows_raw_args("cmd.exe", &cmd_args).unwrap(), cmd_args);
        assert_eq!(windows_raw_args("tool.exe", &args), None);
    }

    #[test]
    fn verbatim_prefix_is_stripped_only_for_drive_and_unc_forms() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\Users\dev\ws"), r"C:\Users\dev\ws");
        assert_eq!(strip_verbatim_prefix(r"\\?\UNC\srv\share\ws"), r"\\srv\share\ws");
        assert_eq!(strip_verbatim_prefix(r"C:\Users\dev\ws"), r"C:\Users\dev\ws");
        assert_eq!(strip_verbatim_prefix(r"\\?\Volume{1234}\ws"), r"\\?\Volume{1234}\ws");
        assert_eq!(strip_verbatim_prefix(r"\\srv\share"), r"\\srv\share");
        assert_eq!(strip_verbatim_prefix("/tmp/ws"), "/tmp/ws");
        assert_eq!(native_path_string(Path::new("/tmp/ws")), "/tmp/ws");
    }

    #[test]
    fn path_entries_are_prepended_with_the_platform_separator() {
        let mut env = vec![("PATH".to_string(), "/usr/bin".to_string())];
        prepend_path_entry_with(&mut env, "/shim", ':');
        assert_eq!(env[0].1, "/shim:/usr/bin");
        let mut win = vec![("PATH".to_string(), r"C:\Windows".to_string())];
        prepend_path_entry_with(&mut win, r"C:\shim", ';');
        assert_eq!(win[0].1, r"C:\shim;C:\Windows");
        let mut empty: Vec<(String, String)> = Vec::new();
        prepend_path_entry_with(&mut empty, r"C:\shim", ';');
        assert_eq!(empty, [("PATH".to_string(), r"C:\shim".to_string())]);
        assert_eq!(PATH_LIST_SEPARATOR, if cfg!(windows) { ';' } else { ':' });
        let mut live = vec![("PATH".to_string(), "base".to_string())];
        prepend_path_entry(&mut live, Path::new("shim"));
        assert_eq!(live[0].1, format!("shim{PATH_LIST_SEPARATOR}base"));
    }

    #[test]
    fn windows_env_allowlist_is_exact_and_inert_off_windows() {
        let want = [
            "SystemRoot",
            "SystemDrive",
            "windir",
            "ComSpec",
            "PATHEXT",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "ProgramData",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "USERNAME",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
        ];
        assert_eq!(WINDOWS_ENV_ALLOWLIST, want);
        assert_eq!(windows_env_allowlist().is_empty(), !cfg!(windows));
        assert!(BASE_ENV_ALLOWLIST.contains(&"PATH"));
    }

    #[test]
    fn host_shell_probe_reports_kind_path_and_readonly_support() {
        let ok = probe_from(Ok(posix("/bin/sh")), true);
        assert_eq!(
            ok,
            HostShellProbe {
                kind: "posix_sh",
                path: Some("/bin/sh".into()),
                readonly_supported: true,
            }
        );
        let cmd = probe_from(Ok(cmd_shell(false)), true);
        assert_eq!((cmd.kind, cmd.readonly_supported), ("cmd", false));
        assert_eq!(cmd.path.as_deref(), Some(r"C:\Windows\System32\cmd.exe"));
        for bad in [probe_from(Err("nope".into()), true), probe_from(Ok(posix("/bin/sh")), false)] {
            assert_eq!(
                bad,
                HostShellProbe {
                    kind: "unavailable",
                    path: None,
                    readonly_supported: false,
                }
            );
        }
        let live = probe_host_shell();
        #[cfg(unix)]
        assert_eq!(
            live,
            HostShellProbe {
                kind: "posix_sh",
                path: Some("/bin/sh".into()),
                readonly_supported: true,
            }
        );
        #[cfg(windows)]
        assert_ne!(live.kind, "");
    }

    #[test]
    fn shell_note_is_appended_on_its_own_line_only_when_present() {
        let make = |output: &str| ShellOutcome {
            exit_code: 0,
            output: output.into(),
            elapsed_ms: 1,
            truncated_ram_cap: false,
            reaped_background: 0,
        };
        let shown = AtomicBool::new(false);
        assert_eq!(append_note_once(make("out"), None, &shown).output, "out");
        assert!(!shown.load(Ordering::Relaxed));
        assert_eq!(append_note_once(make("out"), Some("[n]"), &shown).output, "out\n[n]");
        assert!(shown.load(Ordering::Relaxed));
        let fresh = AtomicBool::new(false);
        assert_eq!(append_note_once(make("out\n"), Some("[n]"), &fresh).output, "out\n[n]");
    }

    #[test]
    fn shell_note_is_emitted_once_per_session_then_suppressed() {
        let make = |output: &str| ShellOutcome {
            exit_code: 0,
            output: output.into(),
            elapsed_ms: 1,
            truncated_ram_cap: false,
            reaped_background: 0,
        };
        let shown = AtomicBool::new(false);
        let first = append_note_once(make("one"), Some(CMD_FALLBACK_NOTE), &shown);
        assert!(first.output.ends_with(CMD_FALLBACK_NOTE));
        for n in 0..3 {
            let later = append_note_once(make("next"), Some(CMD_FALLBACK_NOTE), &shown);
            assert_eq!(later.output, "next", "{n}");
        }
    }

    #[test]
    fn windows_posix_sh_gets_the_command_through_env_not_argv() {
        let sh = posix(r"C:\Program Files\Git\bin\sh.exe");
        for payload in [
            r"echo a\\b",
            r"echo \\srv\share",
            r#"printf '%s' "a\\b" \\\\srv\share"#,
            "echo one\n echo two",
            r"echo 'C:\Users\x' \\",
            "",
        ] {
            let inv = invocation_for(&sh, payload, Some(SandboxPolicy::WorkspaceWrite), true).unwrap();
            assert_eq!(inv.program, r"C:\Program Files\Git\bin\sh.exe");
            assert_eq!(inv.args, ["-c", SH_COMMAND_EVAL_SCRIPT], "{payload}");
            assert_eq!(
                inv.env,
                [(SH_COMMAND_ENV_VAR.to_string(), payload.to_string())],
                "{payload}"
            );
            assert_eq!(inv.note, None);
            let raw = windows_raw_args(&inv.program, &inv.args).unwrap();
            assert_eq!(raw[0], "\"-c\"");
            assert_eq!(parse_msvcrt_arg(&raw[1]), SH_COMMAND_EVAL_SCRIPT);
            assert!(!raw[1].replace("\\\"", "").contains('\\'), "{}", raw[1]);
        }
        let hook = invocation_for(&sh, r"echo \\srv\share", None, true).unwrap();
        assert_eq!(hook.args, ["-c", SH_COMMAND_EVAL_SCRIPT]);
        assert_eq!(hook.env.len(), 1);
    }

    #[test]
    fn non_windows_posix_and_cmd_exe_keep_clean_argv_without_env() {
        let unix = invocation_for(&posix("/bin/sh"), r"echo a\\b", None, false).unwrap();
        assert_eq!(unix.args, ["-c", r"echo a\\b"]);
        assert!(unix.env.is_empty());
        let cmd = invocation_for(&cmd_shell(true), r"echo a\\b \\srv\share", None, true).unwrap();
        assert_eq!(cmd.args, ["/D", "/S", "/C", r#""echo a\\b \\srv\share""#]);
        assert!(cmd.env.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn env_eval_wrapper_runs_the_exact_command_and_hides_its_own_env_var() {
        let payloads = [
            (r"printf '%s' 'a\\b'", r"a\\b"),
            (r"printf '%s' '\\srv\share'", r"\\srv\share"),
            (r#"printf '%s' "x\\y""#, r"x\y"),
            ("printf '%s' \"$AETHER_SH_CMD\"", ""),
            ("printf 'a\\nb'; exit 3", "a\nb"),
        ];
        for (payload, want) in payloads {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(SH_COMMAND_EVAL_SCRIPT)
                .env(SH_COMMAND_ENV_VAR, payload)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{payload}");
            if payload.contains("exit 3") {
                assert_eq!(out.status.code(), Some(3));
            }
        }
        let env_dump = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(SH_COMMAND_EVAL_SCRIPT)
            .env(SH_COMMAND_ENV_VAR, "env")
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&env_dump.stdout).contains(SH_COMMAND_ENV_VAR));
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn strict_seatbelt_fails_closed_off_macos() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let res = run_shell_with_options(
            "echo hi",
            &gate,
            Some(5),
            SandboxConfig::MacOsSeatbelt,
            &blobs,
            None,
        )
        .await;
        assert!(matches!(res, Err(ShellError::SandboxUnavailable)), "{res:?}");
    }

    #[test]
    fn windows_apps_path_demotion_moves_alias_dirs_to_tail() {
        let raw = r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps;C:\Python312;C:\Program Files\Git\usr\bin";
        let demoted = demote_windows_apps_path_entries(raw, ';');
        assert_eq!(
            demoted,
            r"C:\Python312;C:\Program Files\Git\usr\bin;C:\Users\dev\AppData\Local\Microsoft\WindowsApps"
        );
        assert!(windows_apps_precedes_native_in_path(raw, ';'));
        assert!(!windows_apps_precedes_native_in_path(&demoted, ';'));

        let quoted_and_slash =
            r#""C:\Users\dev\AppData\Local\Microsoft\WindowsApps\";/c/Users/dev/AppData/Local/Microsoft/WindowsApps;C:\Tools"#;
        assert_eq!(
            demote_windows_apps_path_entries(quoted_and_slash, ';'),
            r#"C:\Tools;"C:\Users\dev\AppData\Local\Microsoft\WindowsApps\";/c/Users/dev/AppData/Local/Microsoft/WindowsApps"#
        );

        let only_apps = r"C:\Users\dev\AppData\Local\Microsoft\WindowsApps";
        assert_eq!(demote_windows_apps_path_entries(only_apps, ';'), only_apps);
        assert!(!windows_apps_precedes_native_in_path(only_apps, ';'));

        let untouched = "/usr/local/bin:/usr/bin:/bin";
        assert_eq!(demote_windows_apps_path_entries(untouched, ':'), untouched);
        assert!(!windows_apps_precedes_native_in_path(untouched, ':'));
    }

    #[cfg(unix)]
    #[test]
    fn ro_mktemp_shim_falls_back_to_bin_mktemp_for_busybox_layouts() {
        let lines: Vec<&str> = RO_MKTEMP_SHIM.lines().take(3).collect();
        assert_eq!(
            lines,
            [
                "#!/bin/sh",
                "real=/usr/bin/mktemp",
                "[ -x \"$real\" ] || real=/bin/mktemp",
            ]
        );
    }
}
