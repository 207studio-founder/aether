use crate::shell::{
    is_cancelled, native_path_string, read_capped, shell_invocation, verify_stdio_eof_and_abort,
    wait_cancelled, AbortOnDrop,
};
use crate::supervisor::{
    CancelScope, ControlCmd, SpawnSpec, SupervisedProcess, SupervisorEvent, SupervisorLauncher,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

const HOOK_TIMEOUT_SECS: u64 = 10;
const HOOK_CANCEL_WAIT: Duration = Duration::from_secs(3);
const HOOK_HELPER_WAIT: Duration = Duration::from_millis(2_500);
const HOOK_MAX_STDERR_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum HookError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("hook blocked execution: {0}")]
    Blocked(String),
    #[error("hook cancelled ({0})")]
    Cancelled(CancelScope),
    #[error("hook cancellation unconfirmed: {0}")]
    CancelUnconfirmed(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub pre_tool: Vec<String>,
    #[serde(default)]
    pub post_tool: Vec<String>,
}

pub struct HookRunner {
    config: HooksConfig,
    workspace: Option<PathBuf>,
    supervisor: SupervisorLauncher,
}

impl HookRunner {
    pub fn disabled() -> Self {
        Self {
            config: HooksConfig::default(),
            workspace: None,
            supervisor: SupervisorLauncher::resolve_default(),
        }
    }

    pub fn load_from_workspace(workspace: &Path, trust_workspace_hooks: bool) -> Result<Self, HookError> {
        if !trust_workspace_hooks {
            return Ok(Self::disabled());
        }
        let path = workspace.join(".aether").join("hooks.toml");
        if !path.exists() {
            return Ok(Self::disabled());
        }
        let raw = fs::read_to_string(path)?;
        let config: HooksConfig = toml::from_str(&raw)?;
        Ok(Self {
            config,
            workspace: Some(workspace.to_path_buf()),
            supervisor: SupervisorLauncher::resolve_default(),
        })
    }

    pub fn from_config(config: HooksConfig) -> Self {
        Self {
            config,
            workspace: None,
            supervisor: SupervisorLauncher::resolve_default(),
        }
    }

    pub fn with_workspace(mut self, workspace: impl AsRef<Path>) -> Self {
        self.workspace = Some(workspace.as_ref().to_path_buf());
        self
    }

    pub(crate) fn with_workspace_if_unset(mut self, workspace: &Path) -> Self {
        if self.workspace.is_none() {
            self.workspace = Some(workspace.to_path_buf());
        }
        self
    }

    pub fn with_supervisor(mut self, supervisor: SupervisorLauncher) -> Self {
        self.supervisor = supervisor;
        self
    }

    pub async fn run_pre(&self, payload: &serde_json::Value) -> Result<(), HookError> {
        self.run_pre_cancellable(payload, None).await
    }

    pub async fn run_post(&self, payload: &serde_json::Value) -> Result<(), HookError> {
        self.run_post_cancellable(payload, None).await
    }

    pub async fn run_pre_cancellable(
        &self,
        payload: &serde_json::Value,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<(), HookError> {
        Self::run_list_cancellable(
            &self.config.pre_tool,
            payload,
            self.workspace.as_deref(),
            &self.supervisor,
            cancel_rx,
        )
        .await
    }

    pub async fn run_post_cancellable(
        &self,
        payload: &serde_json::Value,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<(), HookError> {
        Self::run_list_cancellable(
            &self.config.post_tool,
            payload,
            self.workspace.as_deref(),
            &self.supervisor,
            cancel_rx,
        )
        .await
    }

    async fn run_list_cancellable(
        cmds: &[String],
        payload: &serde_json::Value,
        workspace: Option<&Path>,
        launcher: &SupervisorLauncher,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<(), HookError> {
        if cmds.is_empty() {
            return Ok(());
        }
        let json_bytes = serde_json::to_vec(payload).unwrap_or_default();
        let cwd = workspace.map(native_path_string).unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| native_path_string(&p))
                .unwrap_or_else(|_| ".".into())
        });
        let env: Vec<(String, String)> = std::env::vars().collect();

        for cmd in cmds {
            if is_cancelled(&cancel_rx) {
                return Err(HookError::Cancelled(CancelScope::NoSubprocess));
            }
            let invocation = shell_invocation(cmd, None)
                .map_err(|e| HookError::Blocked(format!("hook shell unavailable: {e}")))?;
            let mut spec_env = env.clone();
            spec_env.retain(|(k, _)| !invocation.env.iter().any(|(n, _)| k.eq_ignore_ascii_case(n)));
            spec_env.extend(invocation.env);
            let spec = SpawnSpec {
                program: invocation.program,
                args: invocation.args,
                cwd: cwd.clone(),
                env: spec_env,
                timeout_ms: HOOK_TIMEOUT_SECS * 1000,
                cancel_grace_ms: 1500,
                drain_grace_ms: 500,
            };
            let mut sup = SupervisedProcess::spawn(launcher, spec, true)
                .await
                .map_err(|reason| {
                    HookError::CancelUnconfirmed(format!("supervisor start failed: {reason}"))
                })?;

            let stderr_opt = sup.take_stderr();
            let mut err_task = AbortOnDrop::new(tokio::spawn(async move {
                read_capped(stderr_opt, HOOK_MAX_STDERR_BYTES).await
            }));
            let stdout_opt = sup.take_stdout();
            let mut out_task = AbortOnDrop::new(tokio::spawn(async move {
                read_capped(stdout_opt, 0).await
            }));
            let stdin_opt = sup.take_stdin();
            let payload_bytes = json_bytes.clone();
            let mut stdin_task = AbortOnDrop::new(tokio::spawn(async move {
                if let Some(mut stdin) = stdin_opt {
                    let _ = stdin.write_all(&payload_bytes).await;
                    let _ = stdin.shutdown().await;
                }
            }));

            let code = loop {
                enum HookStep {
                    Cancelled,
                    Event(Result<Option<SupervisorEvent>, String>),
                }
                let step = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_rx) => HookStep::Cancelled,
                    ev = sup.next_event() => HookStep::Event(ev),
                };
                match step {
                    HookStep::Cancelled => {
                        stdin_task.abort();
                        return Err(
                            finish_hook_cancel(&mut sup, &mut out_task, &mut err_task).await,
                        );
                    }
                    HookStep::Event(Ok(Some(SupervisorEvent::Spawned))) => continue,
                    HookStep::Event(Ok(Some(SupervisorEvent::ChildExited))) => {
                        if is_cancelled(&cancel_rx) {
                            stdin_task.abort();
                            return Err(
                                finish_hook_cancel(&mut sup, &mut out_task, &mut err_task).await,
                            );
                        }
                        let (err_res, out_res) = tokio::join!(
                            err_task.join_with_timeout(Duration::from_millis(100)),
                            out_task.join_with_timeout(Duration::from_millis(100)),
                        );
                        let mut io_failed = false;
                        let mut err_done = match err_res {
                            Ok(Ok(v)) => Some(v),
                            Ok(Err(_)) | Err(true) => {
                                io_failed = true;
                                Some((Vec::new(), false))
                            }
                            Err(false) => None,
                        };
                        let mut out_done = match out_res {
                            Ok(Ok(v)) => Some(v),
                            Ok(Err(_)) | Err(true) => {
                                io_failed = true;
                                Some((Vec::new(), false))
                            }
                            Err(false) => None,
                        };
                        let mut pipes_closed_cleanly = !io_failed;
                        let mut pre_reaped: Option<(i32, bool)> = None;
                        if err_done.is_none() || out_done.is_none() {
                            if let Err(send_err) = sup.send_cmd(&ControlCmd::KillGroup).await {
                                match await_hook_reaped(&mut sup).await {
                                    Ok((code, true)) => {
                                        pre_reaped = Some((code, true));
                                    }
                                    Ok((_, false)) => {
                                        stdin_task.abort();
                                        err_task.abort();
                                        out_task.abort();
                                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                                        return Err(HookError::CancelUnconfirmed(
                                            "hook child reaped without pinned process-group cleanup signal".into(),
                                        ));
                                    }
                                    Err(ev_err) => {
                                        stdin_task.abort();
                                        err_task.abort();
                                        out_task.abort();
                                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                                        return Err(HookError::CancelUnconfirmed(
                                            if ev_err.contains("before confirming hook reap") {
                                                send_err
                                            } else {
                                                ev_err
                                            },
                                        ));
                                    }
                                }
                            }
                            let wait_err = async {
                                if err_done.is_none() {
                                    Some(err_task.join_with_timeout(Duration::from_millis(250)).await)
                                } else {
                                    None
                                }
                            };
                            let wait_out = async {
                                if out_done.is_none() {
                                    Some(out_task.join_with_timeout(Duration::from_millis(250)).await)
                                } else {
                                    None
                                }
                            };
                            let (err_retry, out_retry) = tokio::join!(wait_err, wait_out);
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
                        }
                        stdin_task.abort();
                        if is_cancelled(&cancel_rx) {
                            if let Some((_, signaled)) = pre_reaped {
                                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                                if signaled && pipes_closed_cleanly {
                                    return Err(HookError::Cancelled(CancelScope::after_reap()));
                                }
                                return Err(HookError::CancelUnconfirmed(
                                    "hook child reaped during cancellation with incomplete process-group cleanup".into(),
                                ));
                            }
                            return Err(
                                finish_hook_cancel(&mut sup, &mut out_task, &mut err_task).await,
                            );
                        }
                        let exit_code = if let Some((code, signaled)) = pre_reaped {
                            sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                            if !signaled {
                                return Err(HookError::CancelUnconfirmed(
                                    "hook child reaped without pinned process-group cleanup signal".into(),
                                ));
                            }
                            code
                        } else {
                            let send_res = sup.send_cmd(&ControlCmd::CleanupAndReap).await;
                            let reaped_res = await_hook_reaped(&mut sup).await;
                            sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                            match reaped_res {
                                Ok((c, true)) => c,
                                Ok((_, false)) => {
                                    return Err(HookError::CancelUnconfirmed(
                                        "hook child reaped without pinned process-group cleanup signal".into(),
                                    ));
                                }
                                Err(ev_err) => {
                                    if let Err(send_err) = send_res {
                                        return Err(HookError::CancelUnconfirmed(
                                            if ev_err.contains("before confirming hook reap") {
                                                send_err
                                            } else {
                                                ev_err
                                            },
                                        ));
                                    }
                                    return Err(HookError::CancelUnconfirmed(ev_err));
                                }
                            }
                        };
                        if !pipes_closed_cleanly {
                            return Err(HookError::CancelUnconfirmed(
                                "hook child exited but stdio pipe remained open after process-group cleanup; escaped descendant suspected".into(),
                            ));
                        }
                        let _ = out_done;
                        let (err_bytes, _err_capped) = err_done.unwrap_or_default();
                        break (exit_code, err_bytes);
                    }
                    HookStep::Event(Ok(Some(SupervisorEvent::Reaped {
                        exit_code,
                        pgid_signaled,
                        ..
                    }))) => {
                        stdin_task.abort();
                        let (out_res, err_res) = tokio::join!(
                            out_task.join_with_timeout(Duration::from_millis(250)),
                            err_task.join_with_timeout(Duration::from_millis(250)),
                        );
                        let out_ok = matches!(out_res, Ok(Ok(_)));
                        if !out_ok {
                            out_task.abort();
                        }
                        let err_pair = match err_res {
                            Ok(Ok(v)) => Some(v),
                            _ => {
                                err_task.abort();
                                None
                            }
                        };
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        if !pgid_signaled {
                            return Err(HookError::CancelUnconfirmed(
                                "hook child reaped without pinned process-group cleanup signal".into(),
                            ));
                        }
                        let Some((err_bytes, _)) = err_pair.filter(|_| out_ok) else {
                            return Err(HookError::CancelUnconfirmed(
                                "hook child reaped but stdio pipe remained open; escaped descendant suspected".into(),
                            ));
                        };
                        if is_cancelled(&cancel_rx) {
                            return Err(HookError::Cancelled(CancelScope::after_reap()));
                        }
                        break (exit_code, err_bytes);
                    }
                    HookStep::Event(Ok(Some(SupervisorEvent::TimedOut {
                        direct_child_reaped: true,
                        pgid_signaled: true,
                        ..
                    }))) => {
                        stdin_task.abort();
                        let eof_ok = verify_stdio_eof_and_abort(&mut out_task, &mut err_task).await;
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        if eof_ok {
                            return Err(HookError::Blocked(format!(
                                "hook timed out after {HOOK_TIMEOUT_SECS}s: {cmd}"
                            )));
                        }
                        return Err(HookError::CancelUnconfirmed(format!(
                            "hook timed out after {HOOK_TIMEOUT_SECS}s and stdio pipe remained open: {cmd}"
                        )));
                    }
                    HookStep::Event(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                        stdin_task.abort();
                        out_task.abort();
                        err_task.abort();
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        return Err(HookError::CancelUnconfirmed(reason));
                    }
                    HookStep::Event(Ok(Some(other))) => {
                        stdin_task.abort();
                        out_task.abort();
                        err_task.abort();
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        return Err(HookError::CancelUnconfirmed(format!(
                            "unexpected supervisor hook event: {other:?}"
                        )));
                    }
                    HookStep::Event(Ok(None)) => {
                        stdin_task.abort();
                        out_task.abort();
                        err_task.abort();
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        return Err(HookError::CancelUnconfirmed(
                            "supervisor exited prematurely during hook".into(),
                        ));
                    }
                    HookStep::Event(Err(reason)) => {
                        stdin_task.abort();
                        out_task.abort();
                        err_task.abort();
                        sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                        return Err(HookError::CancelUnconfirmed(reason));
                    }
                }
            };

            let (exit_code, err_bytes) = code;
            match exit_code {
                0 => continue,
                2 => {
                    let msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
                    return Err(HookError::Blocked(if msg.is_empty() {
                        format!("blocked by hook: {cmd}")
                    } else {
                        msg
                    }));
                }
                other => {
                    let msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
                    return Err(HookError::Blocked(format!(
                        "hook exited with {:?}: {}",
                        Some(other),
                        msg
                    )));
                }
            }
        }
        Ok(())
    }
}

async fn await_hook_reaped(sup: &mut SupervisedProcess) -> Result<(i32, bool), String> {
    let deadline = tokio::time::Instant::now() + HOOK_CANCEL_WAIT;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timed out waiting for hook supervisor Reaped event".into());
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
            Ok(Ok(None)) => return Err("supervisor exited before confirming hook reap".into()),
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("timed out waiting for hook supervisor Reaped event".into()),
        }
    }
}

async fn finish_hook_cancel(
    sup: &mut SupervisedProcess,
    out_task: &mut AbortOnDrop<Result<(Vec<u8>, bool), String>>,
    err_task: &mut AbortOnDrop<Result<(Vec<u8>, bool), String>>,
) -> HookError {
    let send_err = sup.send_cancel_once().await.err();
    let deadline = tokio::time::Instant::now() + HOOK_CANCEL_WAIT;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            out_task.abort();
            err_task.abort();
            sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
            return HookError::CancelUnconfirmed(
                send_err.unwrap_or_else(|| {
                    "timed out waiting for supervisor hook cancellation confirmation".into()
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
                let eof_ok = verify_stdio_eof_and_abort(out_task, err_task).await;
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                if eof_ok {
                    return HookError::Cancelled(scope);
                }
                return HookError::CancelUnconfirmed(
                    "hook stdio pipe remained open after direct child exit; escaped descendant suspected"
                        .into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: true,
                ..
            }))) => {
                let eof_ok = verify_stdio_eof_and_abort(out_task, err_task).await;
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                if eof_ok {
                    return HookError::Cancelled(CancelScope::after_reap());
                }
                return HookError::CancelUnconfirmed(
                    "hook stdio pipe remained open after child reap; escaped descendant suspected"
                        .into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                pgid_signaled: false,
                ..
            }))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(
                    "hook child exited and reaped before pinned process-group cancel signal was applied"
                        .into(),
                );
            }
            Ok(Ok(Some(SupervisorEvent::Unconfirmed { reason }))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(reason);
            }
            Ok(Ok(Some(other))) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(format!(
                    "unexpected supervisor hook event: {other:?}"
                ));
            }
            Ok(Ok(None)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(
                    send_err.unwrap_or_else(|| "supervisor exited before confirming hook cancellation".into()),
                );
            }
            Ok(Err(reason)) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(reason);
            }
            Err(_) => {
                out_task.abort();
                err_task.abort();
                sup.wait_helper_exit(HOOK_HELPER_WAIT).await;
                return HookError::CancelUnconfirmed(
                    send_err.unwrap_or_else(|| {
                        "timed out waiting for supervisor hook cancellation confirmation".into()
                    }),
                );
            }
        }
    }
}
