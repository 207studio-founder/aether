use crate::shell::{native_path_string, verify_stdio_eof_and_abort, AbortOnDrop};
use crate::supervisor::{
    CancelScope, ControlCmd, SpawnSpec, SupervisedProcess, SupervisorEvent, SupervisorLauncher,
};
use aether_core::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

const MAX_DRIVER_LINE_BYTES: usize = 64 * 1024;
const DRIVER_CANCEL_GRACE_MS: u64 = 2_000;
const DRIVER_DRAIN_GRACE_MS: u64 = 1_000;
const DRIVER_HELPER_WAIT: Duration =
    Duration::from_millis(DRIVER_CANCEL_GRACE_MS + DRIVER_DRAIN_GRACE_MS + 500);

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("driver exited with code {0:?}")]
    ProcessExited(Option<i32>),
    #[error("native zero-tax violation: {0}")]
    NativeTaxViolation(String),
    #[error("session not open")]
    NotOpen,
    #[error("supervisor error: {0}")]
    Supervisor(String),
    #[error("driver cancellation unconfirmed: {0}")]
    CancelUnconfirmed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    DirectHttp,
    JsonRpc,
    StreamJson,
    Acp,
    Pty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectionMode {
    Native,
    Assisted,
    Managed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthBoundary {
    OfficialApiByok,
    OfficialCliNative,
    UserConfiguredOAuthPool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverManifest {
    pub id: String,
    pub binary: String,
    pub transport: TransportKind,
    #[serde(default)]
    pub args: Vec<String>,
    pub auth_boundary: AuthBoundary,
    #[serde(default)]
    pub supports_resume: bool,
    #[serde(default)]
    pub supports_steer: bool,
    #[serde(default)]
    pub supports_usage: bool,
    #[serde(default)]
    pub zero_idle_reap: bool,
}

impl DriverManifest {
    pub fn from_toml(raw: &str) -> Result<Self, DriverError> {
        Ok(toml::from_str(raw)?)
    }

    pub fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            transport: self.transport,
            supports_resume: self.supports_resume,
            supports_steer: self.supports_steer,
            supports_usage: self.supports_usage,
            zero_idle_processes: self.zero_idle_reap,
        }
    }
}

pub fn builtin_manifests() -> BTreeMap<String, DriverManifest> {
    let list = vec![
        DriverManifest {
            id: "aether-direct".into(),
            binary: "self".into(),
            transport: TransportKind::DirectHttp,
            args: vec![],
            auth_boundary: AuthBoundary::OfficialApiByok,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "claude".into(),
            binary: "claude".into(),
            transport: TransportKind::StreamJson,
            args: vec!["-p".into(), "--output-format".into(), "stream-json".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: false,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "codex".into(),
            binary: "codex".into(),
            transport: TransportKind::JsonRpc,
            args: vec!["app-server".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "gemini".into(),
            binary: "gemini".into(),
            transport: TransportKind::StreamJson,
            args: vec!["--output-format".into(), "stream-json".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: false,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "pi".into(),
            binary: "pi".into(),
            transport: TransportKind::JsonRpc,
            args: vec!["--mode".into(), "rpc".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "opencode".into(),
            binary: "opencode".into(),
            transport: TransportKind::Acp,
            args: vec!["acp".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "antigravity".into(),
            binary: "agy".into(),
            transport: TransportKind::Acp,
            args: vec!["acp".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "aider".into(),
            binary: "aider".into(),
            transport: TransportKind::Pty,
            args: vec!["--yes-always".into()],
            auth_boundary: AuthBoundary::OfficialApiByok,
            supports_resume: false,
            supports_steer: false,
            supports_usage: false,
            zero_idle_reap: true,
        },
    ];
    list.into_iter().map(|m| (m.id.clone(), m)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCapabilities {
    pub transport: TransportKind,
    pub supports_resume: bool,
    pub supports_steer: bool,
    pub supports_usage: bool,
    pub zero_idle_processes: bool,
}

#[derive(Debug, Clone)]
pub struct DriverSessionSpec {
    pub cwd: PathBuf,
    pub mode: InjectionMode,
    pub prompt: String,
    pub resume_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverEvent {
    TextDelta(String),
    ToolNotice(String),
    Usage(Usage),
    Done(i32),
    Cancelled {
        scope: CancelScope,
        full_tree_verified: bool,
    },
    TimedOut {
        scope: CancelScope,
        full_tree_verified: bool,
    },
    CancelUnconfirmed(String),
}

pub fn compose_prompt(user_prompt: &str, mode: InjectionMode) -> String {
    match mode {
        InjectionMode::Native => user_prompt.to_string(),
        InjectionMode::Assisted => {
            format!("Use `aether ctx` or `cst find <query>` for extra tools.\n\n{user_prompt}")
        }
        InjectionMode::Managed => user_prompt.to_string(),
    }
}

pub fn verify_native_zero_tax(user_prompt: &str, mode: InjectionMode) -> Result<usize, DriverError> {
    let composed = compose_prompt(user_prompt, mode);
    let extra_bytes = composed.len().saturating_sub(user_prompt.len());
    if mode == InjectionMode::Native && (extra_bytes != 0 || composed != user_prompt) {
        return Err(DriverError::NativeTaxViolation(format!(
            "expected 0 extra bytes in Native mode, got {extra_bytes}"
        )));
    }
    Ok(extra_bytes)
}

pub fn parse_transport_line(transport: TransportKind, line: &str) -> Option<DriverEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match transport {
        TransportKind::Pty => Some(DriverEvent::TextDelta(format!("{line}\n"))),
        TransportKind::StreamJson | TransportKind::JsonRpc | TransportKind::Acp | TransportKind::DirectHttp => {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(delta) = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("text").and_then(Value::as_str))
                    .or_else(|| v.get("params").and_then(|p| p.get("delta")).and_then(Value::as_str))
                {
                    return Some(DriverEvent::TextDelta(delta.to_string()));
                }
                if let Some(u) = v.get("usage") {
                    let raw_input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cache_read_tokens = u
                        .get("cache_read_input_tokens")
                        .or_else(|| u.get("cached_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_write_tokens = u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let input_tokens = if u.get("cached_tokens").is_some() {
                        raw_input.saturating_sub(cache_read_tokens)
                    } else {
                        raw_input
                    };
                    return Some(DriverEvent::Usage(Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    }));
                }
                if let Some(tool) = v.get("tool").and_then(Value::as_str) {
                    return Some(DriverEvent::ToolNotice(tool.to_string()));
                }
            }
            Some(DriverEvent::TextDelta(format!("{trimmed}\n")))
        }
    }
}

fn reject_windows_batch_binary(binary: &str, windows: bool) -> Result<(), String> {
    if !windows {
        return Ok(());
    }
    let is_batch = std::path::Path::new(binary)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if is_batch {
        return Err(format!(
            "driver binary {binary} is a .cmd/.bat script and cmd.exe cannot safely receive arbitrary arguments; point the driver at the underlying .exe"
        ));
    }
    Ok(())
}

pub struct SubprocessDriver {
    manifest: DriverManifest,
    active_cancel: Option<watch::Sender<bool>>,
    active_done: Option<oneshot::Receiver<Result<CancelScope, String>>>,
    active_running: Arc<AtomicBool>,
    launcher: SupervisorLauncher,
}

impl SubprocessDriver {
    pub fn new(manifest: DriverManifest) -> Self {
        Self {
            manifest,
            active_cancel: None,
            active_done: None,
            active_running: Arc::new(AtomicBool::new(false)),
            launcher: SupervisorLauncher::resolve_default(),
        }
    }

    pub fn with_supervisor(mut self, launcher: SupervisorLauncher) -> Self {
        self.launcher = launcher;
        self
    }

    pub fn manifest(&self) -> &DriverManifest {
        &self.manifest
    }

    pub fn capabilities(&self) -> DriverCapabilities {
        self.manifest.capabilities()
    }

    pub fn active_process_count(&self) -> usize {
        if self.active_running.load(Ordering::SeqCst) {
            1
        } else {
            0
        }
    }

    pub async fn run_once(&mut self, spec: DriverSessionSpec) -> Result<mpsc::Receiver<DriverEvent>, DriverError> {
        if self.active_cancel.is_some() || self.active_done.is_some() || self.active_process_count() > 0 {
            self.close().await?;
        }
        let prompt = compose_prompt(&spec.prompt, spec.mode);
        let _ = verify_native_zero_tax(&spec.prompt, spec.mode)?;
        reject_windows_batch_binary(&self.manifest.binary, cfg!(windows))
            .map_err(DriverError::Supervisor)?;

        let spawn_spec = SpawnSpec {
            program: self.manifest.binary.clone(),
            args: self.manifest.args.clone(),
            cwd: native_path_string(&spec.cwd),
            env: std::env::vars().collect(),
            timeout_ms: 300_000,
            cancel_grace_ms: DRIVER_CANCEL_GRACE_MS,
            drain_grace_ms: DRIVER_DRAIN_GRACE_MS,
        };
        let mut sup = SupervisedProcess::spawn(&self.launcher, spawn_spec, true)
            .await
            .map_err(DriverError::Supervisor)?;

        let stdin = sup.take_stdin();
        let stdout = sup.take_stdout();
        let stderr = sup.take_stderr();
        let transport = self.manifest.transport;
        let prompt_bytes = prompt.into_bytes();
        let (tx, rx) = mpsc::channel(64);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = oneshot::channel();
        self.active_running.store(true, Ordering::SeqCst);
        let active_running = self.active_running.clone();
        self.active_cancel = Some(cancel_tx);
        self.active_done = Some(done_rx);

        tokio::spawn(async move {
            let (drain_mode_tx, mut drain_mode_rx) = watch::channel(false);
            let mut stdin_task = AbortOnDrop::new(tokio::spawn(async move {
                if let Some(mut s) = stdin {
                    let _ = s.write_all(&prompt_bytes).await;
                    let _ = s.shutdown().await;
                }
            }));
            let mut err_drain = AbortOnDrop::new(tokio::spawn(async move {
                drain_raw_bytes(stderr).await
            }));
            let out_tx = tx.clone();
            let mut out_drain = AbortOnDrop::new(tokio::spawn(async move {
                drain_driver_stdout(stdout, transport, out_tx, &mut drain_mode_rx).await
            }));

            let terminal = loop {
                enum Step {
                    Cancel,
                    Event(Result<Option<SupervisorEvent>, String>),
                }
                let step = tokio::select! {
                    biased;
                    _ = async {
                        loop {
                            if *cancel_rx.borrow() {
                                break;
                            }
                            if cancel_rx.changed().await.is_err() {
                                break;
                            }
                        }
                    } => Step::Cancel,
                    ev = sup.next_event() => Step::Event(ev),
                };
                match step {
                    Step::Cancel => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        break finish_driver_cancel_wait(&mut sup, &mut out_drain, &mut err_drain).await;
                    }
                    Step::Event(Ok(Some(SupervisorEvent::Spawned))) => continue,
                    Step::Event(Ok(Some(SupervisorEvent::ChildExited))) => {
                        let _ = drain_mode_tx.send(true);
                        let (out_res, err_res) = tokio::join!(
                            out_drain.join_with_timeout(Duration::from_millis(100)),
                            err_drain.join_with_timeout(Duration::from_millis(100)),
                        );
                        let mut io_failed = matches!(out_res, Ok(Err(_)) | Err(true))
                            || matches!(err_res, Ok(Err(_)) | Err(true));
                        let out_pending = matches!(out_res, Err(false));
                        let err_pending = matches!(err_res, Err(false));
                        let mut pipes_closed_cleanly = !io_failed;
                        let mut pre_reaped: Option<(i32, bool)> = None;
                        if out_pending || err_pending {
                            if let Err(send_err) = sup.send_cmd(&ControlCmd::KillGroup).await {
                                match await_driver_reaped(&mut sup).await {
                                    Ok((code, true)) => {
                                        pre_reaped = Some((code, true));
                                    }
                                    Ok((_, false)) => {
                                        stdin_task.abort();
                                        out_drain.abort();
                                        err_drain.abort();
                                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                                        break DriverTerminal::Unconfirmed(
                                            "driver child reaped without pinned process-group cleanup signal".into(),
                                        );
                                    }
                                    Err(ev_err) => {
                                        stdin_task.abort();
                                        out_drain.abort();
                                        err_drain.abort();
                                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                                        break DriverTerminal::Unconfirmed(
                                            if ev_err.contains("before confirming driver reap") {
                                                send_err
                                            } else {
                                                ev_err
                                            },
                                        );
                                    }
                                }
                            }
                            let wait_out = async {
                                if out_pending {
                                    Some(out_drain.join_with_timeout(Duration::from_millis(250)).await)
                                } else {
                                    None
                                }
                            };
                            let wait_err = async {
                                if err_pending {
                                    Some(err_drain.join_with_timeout(Duration::from_millis(250)).await)
                                } else {
                                    None
                                }
                            };
                            let (out_retry, err_retry) = tokio::join!(wait_out, wait_err);
                            if let Some(res) = out_retry {
                                match res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) | Err(true) => {
                                        io_failed = true;
                                        pipes_closed_cleanly = false;
                                    }
                                    Err(false) => {
                                        pipes_closed_cleanly = false;
                                        out_drain.abort();
                                    }
                                }
                            }
                            if let Some(res) = err_retry {
                                match res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(_)) | Err(true) => {
                                        io_failed = true;
                                        pipes_closed_cleanly = false;
                                    }
                                    Err(false) => {
                                        pipes_closed_cleanly = false;
                                        err_drain.abort();
                                    }
                                }
                            }
                        }
                        let _ = io_failed;
                        stdin_task.abort();
                        if *cancel_rx.borrow() {
                            if let Some((_, signaled)) = pre_reaped {
                                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                                if signaled && pipes_closed_cleanly {
                                    break DriverTerminal::Cancelled(
                                        CancelScope::DirectChildAndPinnedPgid,
                                    );
                                }
                                break DriverTerminal::Unconfirmed(
                                    "driver child reaped during cancellation with incomplete process-group cleanup".into(),
                                );
                            }
                            break finish_driver_cancel_wait(&mut sup, &mut out_drain, &mut err_drain).await;
                        }
                        let exit_code = if let Some((code, signaled)) = pre_reaped {
                            sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                            if !signaled {
                                break DriverTerminal::Unconfirmed(
                                    "driver child reaped without pinned process-group cleanup signal".into(),
                                );
                            }
                            code
                        } else {
                            let send_res = sup.send_cmd(&ControlCmd::CleanupAndReap).await;
                            let reaped_res = await_driver_reaped(&mut sup).await;
                            sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                            match reaped_res {
                                Ok((code, true)) => code,
                                Ok((_, false)) => {
                                    break DriverTerminal::Unconfirmed(
                                        "driver child reaped without pinned process-group cleanup signal".into(),
                                    );
                                }
                                Err(ev_err) => {
                                    if let Err(send_err) = send_res {
                                        break DriverTerminal::Unconfirmed(
                                            if ev_err.contains("before confirming driver reap") {
                                                send_err
                                            } else {
                                                ev_err
                                            },
                                        );
                                    }
                                    break DriverTerminal::Unconfirmed(ev_err);
                                }
                            }
                        };
                        if !pipes_closed_cleanly {
                            break DriverTerminal::Unconfirmed(
                                "driver child exited but stdio pipe remained open after process-group cleanup; escaped descendant suspected".into(),
                            );
                        }
                        break DriverTerminal::Exited(exit_code);
                    }
                    Step::Event(Ok(Some(SupervisorEvent::Reaped {
                        exit_code,
                        pgid_signaled,
                        ..
                    }))) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        let eof_ok = verify_stdio_eof_and_abort(&mut out_drain, &mut err_drain).await;
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        if !pgid_signaled {
                            break DriverTerminal::Unconfirmed(
                                "driver child reaped without pinned process-group cleanup signal".into(),
                            );
                        }
                        if eof_ok {
                            break DriverTerminal::Exited(exit_code);
                        }
                        break DriverTerminal::Unconfirmed(
                            "driver child reaped but stdio pipe remained open; escaped descendant suspected".into(),
                        );
                    }
                    Step::Event(Ok(Some(SupervisorEvent::TimedOut {
                        direct_child_reaped: true,
                        pgid_signaled: true,
                        scope,
                        ..
                    }))) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        let eof_ok = verify_stdio_eof_and_abort(&mut out_drain, &mut err_drain).await;
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        if eof_ok {
                            break DriverTerminal::TimedOut(scope);
                        }
                        break DriverTerminal::Unconfirmed(
                            "driver timed out and stdio pipe remained open; escaped descendant suspected".into(),
                        );
                    }
                    Step::Event(Ok(Some(SupervisorEvent::Cancelled {
                        direct_child_reaped: true,
                        pgid_signaled: true,
                        scope,
                        ..
                    }))) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        let eof_ok = verify_stdio_eof_and_abort(&mut out_drain, &mut err_drain).await;
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        if eof_ok {
                            break DriverTerminal::Cancelled(scope);
                        }
                        break DriverTerminal::Unconfirmed(
                            "driver stdio pipe remained open after cancellation; escaped descendant suspected".into(),
                        );
                    }
                    Step::Event(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        out_drain.abort();
                        err_drain.abort();
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        break DriverTerminal::Unconfirmed(reason);
                    }
                    Step::Event(Ok(Some(other))) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        out_drain.abort();
                        err_drain.abort();
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        break DriverTerminal::Unconfirmed(format!(
                            "unexpected supervisor event during driver run: {other:?}"
                        ));
                    }
                    Step::Event(Ok(None)) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        out_drain.abort();
                        err_drain.abort();
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        break DriverTerminal::Unconfirmed(
                            "supervisor exited prematurely without terminal driver status".into(),
                        );
                    }
                    Step::Event(Err(reason)) => {
                        stdin_task.abort();
                        let _ = drain_mode_tx.send(true);
                        out_drain.abort();
                        err_drain.abort();
                        sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                        break DriverTerminal::Unconfirmed(reason);
                    }
                }
            };

            let (terminal_event, done_status) = match terminal {
                DriverTerminal::Exited(code) => {
                    (DriverEvent::Done(code), Ok(CancelScope::NoSubprocess))
                }
                DriverTerminal::Cancelled(scope) => (
                    DriverEvent::Cancelled {
                        scope,
                        full_tree_verified: scope.full_tree_verified(),
                    },
                    Ok(scope),
                ),
                DriverTerminal::TimedOut(scope) => (
                    DriverEvent::TimedOut {
                        scope,
                        full_tree_verified: scope.full_tree_verified(),
                    },
                    Ok(scope),
                ),
                DriverTerminal::Unconfirmed(reason) => {
                    (DriverEvent::CancelUnconfirmed(reason.clone()), Err(reason))
                }
            };
            active_running.store(false, Ordering::SeqCst);
            let _ = drain_mode_tx.send(true);
            drop(cancel_rx);
            let _ = done_tx.send(done_status);
            let _ = tokio::time::timeout(Duration::from_millis(250), tx.send(terminal_event)).await;
        });

        Ok(rx)
    }

    pub async fn close(&mut self) -> Result<(), DriverError> {
        if let Some(cancel_tx) = self.active_cancel.take() {
            let _ = cancel_tx.send(true);
        }
        let res = if let Some(done_rx) = self.active_done.take() {
            match tokio::time::timeout(Duration::from_secs(4), done_rx).await {
                Ok(Ok(Ok(_scope))) => Ok(()),
                Ok(Ok(Err(reason))) => Err(DriverError::CancelUnconfirmed(reason)),
                Ok(Err(_)) => Err(DriverError::CancelUnconfirmed(
                    "driver monitor task dropped before confirming termination".into(),
                )),
                Err(_) => Err(DriverError::CancelUnconfirmed(
                    "timed out waiting for driver supervisor termination confirmation".into(),
                )),
            }
        } else {
            Ok(())
        };
        if res.is_ok() {
            self.active_running.store(false, Ordering::SeqCst);
        }
        res
    }
}

async fn drain_raw_bytes<R: AsyncRead + Unpin>(reader_opt: Option<R>) -> Result<(), String> {
    let Some(mut reader) = reader_opt else {
        return Ok(());
    };
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("driver stderr read error: {e}")),
        }
    }
}

async fn send_driver_event(
    out_tx: &mpsc::Sender<DriverEvent>,
    drain_mode_rx: &mut watch::Receiver<bool>,
    tx_open: &mut bool,
    ev: DriverEvent,
) {
    if !*tx_open {
        return;
    }
    if *drain_mode_rx.borrow() {
        if let Err(mpsc::error::TrySendError::Closed(_)) = out_tx.try_send(ev) {
            *tx_open = false;
        }
        return;
    }
    tokio::select! {
        biased;
        _ = drain_mode_rx.changed() => {
            if let Err(mpsc::error::TrySendError::Closed(_)) = out_tx.try_send(ev) {
                *tx_open = false;
            }
        }
        permit = out_tx.reserve() => {
            match permit {
                Ok(p) => p.send(ev),
                Err(_) => *tx_open = false,
            }
        }
    }
}

async fn drain_driver_stdout<R: AsyncRead + Unpin>(
    reader_opt: Option<R>,
    transport: TransportKind,
    out_tx: mpsc::Sender<DriverEvent>,
    drain_mode_rx: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let Some(mut reader) = reader_opt else {
        return Ok(());
    };
    let mut tx_open = true;
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).into_owned();
                    pending.clear();
                    if let Some(ev) = parse_transport_line(transport, &line) {
                        send_driver_event(&out_tx, drain_mode_rx, &mut tx_open, ev).await;
                    }
                }
                return Ok(());
            }
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' {
                        let line = String::from_utf8_lossy(&pending).into_owned();
                        pending.clear();
                        if let Some(ev) = parse_transport_line(transport, &line) {
                            send_driver_event(&out_tx, drain_mode_rx, &mut tx_open, ev).await;
                        }
                    } else {
                        pending.push(b);
                        if pending.len() >= MAX_DRIVER_LINE_BYTES {
                            let line = String::from_utf8_lossy(&pending).into_owned();
                            pending.clear();
                            if let Some(ev) = parse_transport_line(transport, &line) {
                                send_driver_event(&out_tx, drain_mode_rx, &mut tx_open, ev).await;
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("driver stdout read error: {e}")),
        }
    }
}

enum DriverTerminal {
    Exited(i32),
    Cancelled(CancelScope),
    TimedOut(CancelScope),
    Unconfirmed(String),
}

async fn await_driver_reaped(sup: &mut SupervisedProcess) -> Result<(i32, bool), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for driver supervisor Reaped event".into());
        }
        match tokio::time::timeout(rem, sup.next_event()).await {
            Ok(Ok(Some(SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled,
                ..
            }))) => return Ok((exit_code, pgid_signaled)),
            Ok(Ok(Some(SupervisorEvent::ChildExited | SupervisorEvent::Spawned))) => continue,
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => return Err(reason),
            Ok(Ok(Some(other))) => return Err(format!("unexpected supervisor event: {other:?}")),
            Ok(Ok(None)) => return Err("supervisor exited before confirming driver reap".into()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("timed out waiting for driver supervisor Reaped event".into()),
        }
    }
}

async fn finish_driver_cancel_wait(
    sup: &mut SupervisedProcess,
    out_drain: &mut AbortOnDrop<Result<(), String>>,
    err_drain: &mut AbortOnDrop<Result<(), String>>,
) -> DriverTerminal {
    let send_err = sup.send_cancel_once().await.err();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            out_drain.abort();
            err_drain.abort();
            sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
            return DriverTerminal::Unconfirmed(
                send_err.unwrap_or_else(|| {
                    "timed out waiting for driver supervisor cancellation confirmation".into()
                }),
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
                let eof_ok = verify_stdio_eof_and_abort(out_drain, err_drain).await;
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                if eof_ok {
                    return DriverTerminal::Cancelled(scope);
                }
                return DriverTerminal::Unconfirmed(
                    "driver stdio pipe remained open after cancellation; escaped descendant suspected".into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: true,
                ..
            }))) => {
                let eof_ok = verify_stdio_eof_and_abort(out_drain, err_drain).await;
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                if eof_ok {
                    return DriverTerminal::Cancelled(CancelScope::DirectChildAndPinnedPgid);
                }
                return DriverTerminal::Unconfirmed(
                    "driver stdio pipe remained open after child reap; escaped descendant suspected".into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: false,
                ..
            }))) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(
                    "driver child exited and reaped before pinned process-group cancel signal was applied".into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(reason);
            }
            Ok(Ok(Some(other))) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(format!(
                    "unexpected supervisor driver cancel event: {other:?}"
                ));
            }
            Ok(Ok(None)) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(
                    send_err.unwrap_or_else(|| {
                        "supervisor exited before confirming driver cancellation".into()
                    }),
                );
            }
            Ok(Err(reason)) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(reason);
            }
            Err(_) => {
                out_drain.abort();
                err_drain.abort();
                sup.wait_helper_exit(DRIVER_HELPER_WAIT).await;
                return DriverTerminal::Unconfirmed(
                    send_err.unwrap_or_else(|| {
                        "timed out waiting for driver supervisor cancellation confirmation".into()
                    }),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::reject_windows_batch_binary;

    #[test]
    fn windows_rejects_cmd_and_bat_driver_binaries_with_an_explicit_error() {
        for binary in [
            "claude.cmd",
            "CLAUDE.CMD",
            r"C:\npm\codex.bat",
            r"C:\Program Files\x\agent.Bat",
        ] {
            let err = reject_windows_batch_binary(binary, true).unwrap_err();
            assert!(err.contains(binary) && err.contains(".cmd/.bat"), "{err}");
            assert!(err.contains("underlying .exe"), "{err}");
            assert!(reject_windows_batch_binary(binary, false).is_ok(), "{binary}");
        }
        for binary in ["claude.exe", "claude", r"C:\bin\agent.exe", "cmd.exe", "a.cmdx", "bat"] {
            assert!(reject_windows_batch_binary(binary, true).is_ok(), "{binary}");
        }
    }
}
