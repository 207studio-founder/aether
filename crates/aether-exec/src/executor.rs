use crate::job_client::{
    format_job_completion, format_job_ticket, new_job_id, start_detached_job, wait_job,
    AsyncJobSpec,
};
use crate::patch::{apply_patch, PatchOp};
use crate::shell::{
    is_cancelled, run_shell_supervised_full, wait_cancelled, ShellError, AETHER_JOB_DIR_ENV,
    AETHER_LEDGER_PATH_ENV,
};
use crate::supervisor::{CancelScope, SupervisorLauncher};
use crate::workspace_watch::{format_conflict_advisory, WorkspaceFileWatch};
use crate::{HookError, HookRunner};
use aether_core::{
    BlobStore, LedgerSource, SessionTree, TaskState, ToolCall, ToolReceipt, ToolReceiptLedger,
    ToolResult,
};
use aether_policy::{is_mutating_shell_cmd, PolicyGate, SandboxConfig, SandboxPolicy};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub struct BatchOutcome {
    pub results: Vec<ToolResult>,
    pub cancelled: bool,
    pub termination_confirmed: bool,
    pub full_tree_verified: bool,
    pub termination_scope: CancelScope,
    pub unconfirmed_reasons: Vec<String>,
}

struct OneOutcome {
    result: ToolResult,
    cancelled: bool,
    termination_confirmed: bool,
    termination_scope: CancelScope,
    unconfirmed_reason: Option<String>,
}

fn merge_cancel_scope(cur: CancelScope, next: CancelScope) -> CancelScope {
    match (cur, next) {
        (CancelScope::DirectChildAndPinnedPgid, _)
        | (_, CancelScope::DirectChildAndPinnedPgid) => CancelScope::DirectChildAndPinnedPgid,
        (CancelScope::ProcessTree, _) | (_, CancelScope::ProcessTree) => CancelScope::ProcessTree,
        (CancelScope::NoSubprocess, CancelScope::NoSubprocess) => CancelScope::NoSubprocess,
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalDecision {
    pub allow: bool,
    pub reason: Option<String>,
}

pub type ApprovalFuture = Pin<Box<dyn Future<Output = Result<ApprovalDecision, String>> + Send>>;
pub type ApprovalFn = Arc<dyn Fn(String, Value) -> ApprovalFuture + Send + Sync>;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CtxOp {
    Checkpoint { label: String },
    Rewind { target: String, note: String },
    Mask { node_id: String },
    InspectBlob {
        blob: String,
        start_line: Option<usize>,
    },
    Status,
}

pub struct ExecContext {
    pub gate: PolicyGate,
    pub sandbox: SandboxConfig,
    pub hooks: HookRunner,
    pub blobs: BlobStore,
    pub tree: Mutex<SessionTree>,
    pub ledger: Mutex<ToolReceiptLedger>,
    pub task_state: Mutex<TaskState>,
    pub turn_id: Mutex<String>,
    pub attempt_id: Mutex<String>,
    pub call_seq: AtomicU64,
    pub vault_dir: Option<PathBuf>,
    pub approver: Option<ApprovalFn>,
    pub supervisor: SupervisorLauncher,
    pub default_shell_timeout_s: Mutex<Option<u64>>,
    pub default_detach_after_s: Mutex<Option<u64>>,
    pub cancel_rx: Mutex<Option<watch::Receiver<bool>>>,
    pub exec_status_dir: Option<PathBuf>,
    pub ledger_path: Option<PathBuf>,
    pub job_dir: Option<PathBuf>,
    pub file_watch: Mutex<WorkspaceFileWatch>,
}

impl ExecContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        workspace: impl AsRef<std::path::Path>,
        policy: SandboxPolicy,
        sandbox: SandboxConfig,
        hooks: HookRunner,
        blobs: BlobStore,
        tree: SessionTree,
        ledger: ToolReceiptLedger,
        task_state: TaskState,
        attempt_id: String,
    ) -> Self {
        let ws = workspace.as_ref();
        Self {
            gate: PolicyGate::new(ws, policy),
            sandbox,
            hooks: hooks.with_workspace_if_unset(ws),
            blobs,
            tree: Mutex::new(tree),
            ledger: Mutex::new(ledger),
            task_state: Mutex::new(task_state),
            turn_id: Mutex::new("turn_1".into()),
            attempt_id: Mutex::new(attempt_id),
            call_seq: AtomicU64::new(0),
            vault_dir: None,
            approver: None,
            supervisor: SupervisorLauncher::resolve_default(),
            default_shell_timeout_s: Mutex::new(Some(60)),
            default_detach_after_s: Mutex::new(None),
            cancel_rx: Mutex::new(None),
            exec_status_dir: None,
            ledger_path: None,
            job_dir: None,
            file_watch: Mutex::new(WorkspaceFileWatch::new()),
        }
    }

    pub fn with_exec_status_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.exec_status_dir = dir;
        self
    }

    pub fn with_ledger_path(mut self, path: Option<PathBuf>) -> Self {
        self.ledger_path = path;
        self
    }

    pub fn with_job_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.job_dir = dir;
        self
    }

    pub fn with_vault_dir(mut self, dir: PathBuf) -> Self {
        self.vault_dir = Some(dir);
        self
    }

    pub fn with_operator_roots(mut self, read_roots: Vec<PathBuf>, write_scratch: Option<PathBuf>) -> Self {
        self.gate = PolicyGate::new(self.gate.workspace(), self.gate.policy())
            .with_operator_roots(read_roots, write_scratch);
        self
    }

    pub fn with_approver(mut self, approver: ApprovalFn) -> Self {
        self.approver = Some(approver);
        self
    }

    pub fn with_supervisor(mut self, supervisor: SupervisorLauncher) -> Self {
        self.hooks = self.hooks.with_supervisor(supervisor.clone());
        self.supervisor = supervisor;
        self
    }

    pub fn set_turn_attempt(&self, turn_id: &str, attempt_id: &str) {
        *self.turn_id.lock().unwrap() = turn_id.to_string();
        *self.attempt_id.lock().unwrap() = attempt_id.to_string();
        self.call_seq.store(0, Ordering::SeqCst);
    }

    pub fn set_default_shell_timeout(&self, timeout_s: Option<u64>) {
        *self.default_shell_timeout_s.lock().unwrap() = timeout_s.filter(|&s| s > 0);
    }

    pub fn default_shell_timeout(&self) -> Option<u64> {
        *self.default_shell_timeout_s.lock().unwrap()
    }

    pub fn set_default_detach_after(&self, detach_after_s: Option<u64>) {
        *self.default_detach_after_s.lock().unwrap() = detach_after_s.filter(|&s| s > 0);
    }

    pub fn default_detach_after(&self) -> Option<u64> {
        *self.default_detach_after_s.lock().unwrap()
    }

    pub fn set_cancel_rx(&self, rx: Option<watch::Receiver<bool>>) {
        *self.cancel_rx.lock().unwrap() = rx;
    }
}

pub struct ToolExecutor {
    ctx: Arc<ExecContext>,
}

impl ToolExecutor {
    pub fn new(ctx: Arc<ExecContext>) -> Self {
        Self { ctx }
    }

    pub fn context(&self) -> &Arc<ExecContext> {
        &self.ctx
    }

    pub async fn execute_one(&self, call: ToolCall) -> ToolResult {
        let seq = self.ctx.call_seq.fetch_add(1, Ordering::SeqCst);
        self.execute_one_with_seq(call, seq).await
    }

    pub async fn execute_one_with_seq(&self, call: ToolCall, seq: u64) -> ToolResult {
        self.execute_one_cancellable(call, seq, None).await.result
    }

    pub async fn execute_one_with_cancel(
        &self,
        call: ToolCall,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> ToolResult {
        let seq = self.ctx.call_seq.fetch_add(1, Ordering::SeqCst);
        self.execute_one_cancellable(call, seq, cancel_rx).await.result
    }

    async fn execute_one_cancellable(
        &self,
        call: ToolCall,
        seq: u64,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> OneOutcome {
        if is_cancelled(&cancel_rx) {
            return OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id,
                    name: call.name,
                    output: "tool execution cancelled before start".into(),
                    is_error: true,
                },
                cancelled: true,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            };
        }

        let turn_id = self.ctx.turn_id.lock().unwrap().clone();
        let receipt_key = ToolReceiptLedger::compute_key(&turn_id, &call.name, &call.arguments, seq);
        let is_receipt_eligible = is_receipt_eligible_call(&call);

        if is_receipt_eligible {
            if let Some(hit) = self.ctx.ledger.lock().unwrap().lookup(&receipt_key).cloned() {
                let mut res = hit.result;
                res.tool_call_id = call.id;
                return OneOutcome {
                    result: res,
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        }

        let hook_payload = serde_json::json!({
            "phase": "pre_tool",
            "tool": call.name,
            "arguments": call.arguments,
        });
        match self
            .ctx
            .hooks
            .run_pre_cancellable(&hook_payload, cancel_rx.clone())
            .await
        {
            Ok(()) => {}
            Err(HookError::Cancelled(scope)) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id,
                        name: call.name,
                        output: format!("tool execution cancelled during pre_tool hook ({scope})"),
                        is_error: true,
                    },
                    cancelled: true,
                    termination_confirmed: true,
                    termination_scope: scope,
                    unconfirmed_reason: None,
                };
            }
            Err(HookError::CancelUnconfirmed(reason)) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id,
                        name: call.name,
                        output: format!("tool cancellation unconfirmed in pre_tool hook: {reason}"),
                        is_error: true,
                    },
                    cancelled: true,
                    termination_confirmed: false,
                    termination_scope: CancelScope::DirectChildAndPinnedPgid,
                    unconfirmed_reason: Some(reason),
                };
            }
            Err(e) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id,
                        name: call.name,
                        output: format!("blocked by pre_tool hook: {e}"),
                        is_error: true,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        }

        if requires_approval(&call) {
            if let Some(approver) = &self.ctx.approver {
                enum ApWait {
                    Cancelled,
                    Done(Result<ApprovalDecision, String>),
                }
                let mut ap_cancel = cancel_rx.clone();
                let ap_res = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut ap_cancel) => ApWait::Cancelled,
                    res = approver(call.name.clone(), call.arguments.clone()) => ApWait::Done(res),
                };
                match ap_res {
                    ApWait::Cancelled => {
                        return OneOutcome {
                            result: ToolResult {
                                tool_call_id: call.id,
                                name: call.name,
                                output: "tool execution cancelled while awaiting approval".into(),
                                is_error: true,
                            },
                            cancelled: true,
                            termination_confirmed: true,
                            termination_scope: CancelScope::NoSubprocess,
                            unconfirmed_reason: None,
                        };
                    }
                    ApWait::Done(Ok(ApprovalDecision { allow: true, .. })) => {}
                    ApWait::Done(Ok(ApprovalDecision { allow: false, reason })) => {
                        return OneOutcome {
                            result: ToolResult {
                                tool_call_id: call.id,
                                name: call.name,
                                output: format!(
                                    "approval denied: {}",
                                    reason.unwrap_or_else(|| "denied by approver".into())
                                ),
                                is_error: true,
                            },
                            cancelled: false,
                            termination_confirmed: true,
                            termination_scope: CancelScope::NoSubprocess,
                            unconfirmed_reason: None,
                        };
                    }
                    ApWait::Done(Err(err)) => {
                        return OneOutcome {
                            result: ToolResult {
                                tool_call_id: call.id,
                                name: call.name,
                                output: format!("approval denied: {err}"),
                                is_error: true,
                            },
                            cancelled: false,
                            termination_confirmed: true,
                            termination_scope: CancelScope::NoSubprocess,
                            unconfirmed_reason: None,
                        };
                    }
                }
            }
        }

        if is_cancelled(&cancel_rx) {
            return OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id,
                    name: call.name,
                    output: "tool execution cancelled before dispatch".into(),
                    is_error: true,
                },
                cancelled: true,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            };
        }

        let mut outcome = self.dispatch_cancellable(&call, cancel_rx.clone()).await;
        if outcome.cancelled {
            return outcome;
        }

        if is_cancelled(&cancel_rx) {
            if is_receipt_eligible && !outcome.result.is_error {
                let attempt_id = self.ctx.attempt_id.lock().unwrap().clone();
                let _ = self.ctx.ledger.lock().unwrap().record(ToolReceipt {
                    key: receipt_key,
                    attempt_id,
                    tool_name: call.name.clone(),
                    result: outcome.result.clone(),
                });
            }
            outcome.cancelled = true;
            return outcome;
        }

        let post_payload = serde_json::json!({
            "phase": "post_tool",
            "tool": call.name,
            "is_error": outcome.result.is_error,
        });
        match self
            .ctx
            .hooks
            .run_post_cancellable(&post_payload, cancel_rx)
            .await
        {
            Ok(()) => {}
            Err(HookError::Cancelled(scope)) => {
                if is_receipt_eligible && !outcome.result.is_error {
                    let attempt_id = self.ctx.attempt_id.lock().unwrap().clone();
                    let _ = self.ctx.ledger.lock().unwrap().record(ToolReceipt {
                        key: receipt_key,
                        attempt_id,
                        tool_name: call.name.clone(),
                        result: outcome.result.clone(),
                    });
                }
                outcome.cancelled = true;
                outcome.termination_scope = merge_cancel_scope(outcome.termination_scope, scope);
                return outcome;
            }
            Err(HookError::CancelUnconfirmed(reason)) => {
                if is_receipt_eligible && !outcome.result.is_error {
                    let attempt_id = self.ctx.attempt_id.lock().unwrap().clone();
                    let _ = self.ctx.ledger.lock().unwrap().record(ToolReceipt {
                        key: receipt_key,
                        attempt_id,
                        tool_name: call.name.clone(),
                        result: outcome.result.clone(),
                    });
                }
                outcome.cancelled = true;
                outcome.termination_confirmed = false;
                outcome.termination_scope = CancelScope::DirectChildAndPinnedPgid;
                outcome.unconfirmed_reason = Some(reason);
                return outcome;
            }
            Err(e) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id,
                        name: call.name,
                        output: format!("blocked by post_tool hook: {e}\n{}", outcome.result.output),
                        is_error: true,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        }

        if is_receipt_eligible && !outcome.result.is_error {
            let attempt_id = self.ctx.attempt_id.lock().unwrap().clone();
            let _ = self.ctx.ledger.lock().unwrap().record(ToolReceipt {
                key: receipt_key,
                attempt_id,
                tool_name: call.name.clone(),
                result: outcome.result.clone(),
            });
        }

        outcome
    }

    pub async fn execute_batch(&self, calls: Vec<ToolCall>) -> Vec<ToolResult> {
        self.execute_batch_cancellable(calls, None).await.results
    }

    pub async fn execute_batch_cancellable(
        &self,
        calls: Vec<ToolCall>,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> BatchOutcome {
        if calls.len() <= 1 || !can_parallelize(&self.ctx.gate, &calls) {
            let mut results = Vec::with_capacity(calls.len());
            let mut cancelled = is_cancelled(&cancel_rx);
            let mut termination_confirmed = true;
            let mut termination_scope = CancelScope::NoSubprocess;
            let mut unconfirmed_reasons = Vec::new();
            for c in calls {
                if cancelled || is_cancelled(&cancel_rx) {
                    cancelled = true;
                    results.push(ToolResult {
                        tool_call_id: c.id,
                        name: c.name,
                        output: "tool execution skipped: turn cancelled".into(),
                        is_error: true,
                    });
                    continue;
                }
                let seq = self.ctx.call_seq.fetch_add(1, Ordering::SeqCst);
                let one = self
                    .execute_one_cancellable(c, seq, cancel_rx.clone())
                    .await;
                cancelled |= one.cancelled;
                termination_confirmed &= one.termination_confirmed;
                termination_scope = merge_cancel_scope(termination_scope, one.termination_scope);
                if let Some(r) = one.unconfirmed_reason {
                    unconfirmed_reasons.push(r);
                }
                results.push(one.result);
            }
            return BatchOutcome {
                results,
                cancelled,
                termination_confirmed,
                full_tree_verified: termination_confirmed && termination_scope.full_tree_verified(),
                termination_scope,
                unconfirmed_reasons,
            };
        }

        let total = calls.len();
        let base_seq = self.ctx.call_seq.fetch_add(total as u64, Ordering::SeqCst);
        let meta: Vec<(String, String)> = calls
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();

        let mut set = JoinSet::new();
        for (idx, call) in calls.into_iter().enumerate() {
            let exec = Self {
                ctx: self.ctx.clone(),
            };
            let seq = base_seq + idx as u64;
            let task_cancel = cancel_rx.clone();
            set.spawn(async move {
                let res = exec.execute_one_cancellable(call, seq, task_cancel).await;
                (idx, res)
            });
        }

        let mut slots: Vec<Option<OneOutcome>> = (0..total).map(|_| None).collect();
        let mut cancel_seen = is_cancelled(&cancel_rx);
        if !cancel_seen {
            loop {
                enum ParallelWait {
                    Joined(Option<Result<(usize, OneOutcome), tokio::task::JoinError>>),
                    Cancelled,
                }
                let waited = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_rx) => ParallelWait::Cancelled,
                    joined = set.join_next() => ParallelWait::Joined(joined),
                };
                match waited {
                    ParallelWait::Cancelled => {
                        cancel_seen = true;
                        break;
                    }
                    ParallelWait::Joined(None) => break,
                    ParallelWait::Joined(Some(Ok((idx, out)))) => {
                        if idx < slots.len() {
                            slots[idx] = Some(out);
                        }
                    }
                    ParallelWait::Joined(Some(Err(_))) => {}
                }
            }
        }

        let mut timed_out_parallel = false;
        if !set.is_empty() {
            let drain = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(joined) = set.join_next().await {
                    if let Ok((idx, out)) = joined {
                        if idx < slots.len() {
                            slots[idx] = Some(out);
                        }
                    }
                }
            })
            .await;
            if drain.is_err() {
                timed_out_parallel = true;
                set.abort_all();
                while let Some(joined) = set.join_next().await {
                    if let Ok((idx, out)) = joined {
                        if idx < slots.len() {
                            slots[idx] = Some(out);
                        }
                    }
                }
            }
        }

        let mut cancelled = cancel_seen || timed_out_parallel;
        let mut termination_confirmed = !timed_out_parallel;
        let mut termination_scope = CancelScope::NoSubprocess;
        let mut unconfirmed_reasons = Vec::new();
        if timed_out_parallel {
            termination_scope = CancelScope::DirectChildAndPinnedPgid;
            unconfirmed_reasons.push("parallel tool task did not exit within cancellation deadline".into());
        }

        let results = slots
            .into_iter()
            .enumerate()
            .map(|(idx, slot)| match slot {
                Some(one) => {
                    cancelled |= one.cancelled;
                    termination_confirmed &= one.termination_confirmed;
                    termination_scope =
                        merge_cancel_scope(termination_scope, one.termination_scope);
                    if let Some(r) = one.unconfirmed_reason {
                        unconfirmed_reasons.push(r);
                    }
                    one.result
                }
                None => ToolResult {
                    tool_call_id: meta[idx].0.clone(),
                    name: meta[idx].1.clone(),
                    output: if timed_out_parallel {
                        "tool cancellation unconfirmed: task did not exit within deadline".into()
                    } else {
                        "tool execution task aborted".into()
                    },
                    is_error: true,
                },
            })
            .collect();

        BatchOutcome {
            results,
            cancelled,
            termination_confirmed,
            full_tree_verified: termination_confirmed && termination_scope.full_tree_verified(),
            termination_scope,
            unconfirmed_reasons,
        }
    }

    async fn dispatch_cancellable(
        &self,
        call: &ToolCall,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> OneOutcome {
        match call.name.as_str() {
            "exec" | "sh" => self.exec_sh_cancellable(call, cancel_rx).await,
            "patch" => OneOutcome {
                result: self.exec_patch(call),
                cancelled: false,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            },
            "ctx" => OneOutcome {
                result: self.exec_ctx(call),
                cancelled: false,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            },
            other => OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("unknown tool: {other}"),
                    is_error: true,
                },
                cancelled: false,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            },
        }
    }

    async fn exec_sh_cancellable(
        &self,
        call: &ToolCall,
        cancel_rx: Option<watch::Receiver<bool>>,
    ) -> OneOutcome {
        let cmd = match call.arguments.get("cmd").and_then(Value::as_str) {
            Some(c) if !c.trim().is_empty() => c,
            _ => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: "missing required string field: cmd".into(),
                        is_error: true,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        };
        let effective_cancel = cancel_rx.or_else(|| self.ctx.cancel_rx.lock().unwrap().clone());
        let timeout_s = match parse_optional_u64_arg(
            call.arguments.get("timeout_s"),
            "timeout_s",
            self.ctx.default_shell_timeout(),
        ) {
            Ok(v) => v,
            Err(msg) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: msg,
                        is_error: true,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        };

        let cwd_override = match call.arguments.get("cwd").and_then(Value::as_str) {
            Some(raw_cwd) if !raw_cwd.trim().is_empty() => {
                match self.ctx.gate.resolve_path(raw_cwd.trim(), false) {
                    Ok(p) if p.is_dir() => Some(p),
                    Ok(_) => {
                        return OneOutcome {
                            result: ToolResult {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                output: format!("invalid cwd: not a directory: {raw_cwd}"),
                                is_error: true,
                            },
                            cancelled: false,
                            termination_confirmed: true,
                            termination_scope: CancelScope::NoSubprocess,
                            unconfirmed_reason: None,
                        };
                    }
                    Err(e) => {
                        return OneOutcome {
                            result: ToolResult {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                output: format!("invalid cwd: {e}"),
                                is_error: true,
                            },
                            cancelled: false,
                            termination_confirmed: true,
                            termination_scope: CancelScope::NoSubprocess,
                            unconfirmed_reason: None,
                        };
                    }
                }
            }
            _ => None,
        };

        let detach_after_s = match parse_optional_u64_arg(
            call.arguments.get("detach_after_s"),
            "detach_after_s",
            self.ctx.default_detach_after(),
        ) {
            Ok(v) => v.filter(|&s| s > 0),
            Err(msg) => {
                return OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: msg,
                        is_error: true,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                };
            }
        };

        if let (Some(secs), Some(job_dir)) = (detach_after_s, self.ctx.job_dir.as_deref()) {
            let trimmed = cmd.trim_start();
            let is_bg_cmd = trimmed.starts_with("bg ") || trimmed == "bg";
            if !is_bg_cmd {
                if let Ok(exe) = std::env::current_exe() {
                    let effective_cwd = cwd_override
                        .clone()
                        .unwrap_or_else(|| self.ctx.gate.workspace().to_path_buf());
                    let job_id = new_job_id();
                    let spec = AsyncJobSpec {
                        id: job_id,
                        cmd: cmd.to_string(),
                        cwd: effective_cwd,
                        workspace: self.ctx.gate.workspace().to_path_buf(),
                        sandbox_policy: self.ctx.gate.policy(),
                        sandbox: self.ctx.sandbox,
                        timeout_s,
                        ledger_path: self.ctx.ledger_path.clone(),
                        blobs_dir: None,
                    };
                    match start_detached_job(job_dir, spec, &exe) {
                        Ok(started) => {
                            let waited = wait_job(
                                job_dir,
                                &started.id,
                                Some(Duration::from_secs(secs)),
                            )
                            .await
                            .unwrap_or(started);
                            let (output, is_error) = if waited.state.is_terminal() {
                                let code = waited.exit_code.unwrap_or(-1);
                                (format_job_completion(&waited), code != 0)
                            } else {
                                (format_job_ticket(&waited, secs), false)
                            };
                            return OneOutcome {
                                result: ToolResult {
                                    tool_call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    output,
                                    is_error,
                                },
                                cancelled: false,
                                termination_confirmed: true,
                                termination_scope: CancelScope::NoSubprocess,
                                unconfirmed_reason: None,
                            };
                        }
                        Err(e) => {
                            return OneOutcome {
                                result: ToolResult {
                                    tool_call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    output: format!("async detach failed: {e}"),
                                    is_error: true,
                                },
                                cancelled: false,
                                termination_confirmed: true,
                                termination_scope: CancelScope::NoSubprocess,
                                unconfirmed_reason: None,
                            };
                        }
                    }
                }
            }
        }

        let mut extra_env = Vec::new();
        let mut extra_write_dirs = Vec::new();
        if let Some(lp) = &self.ctx.ledger_path {
            if let Some(parent) = lp.parent() {
                let _ = std::fs::create_dir_all(parent);
                extra_write_dirs.push(parent.to_path_buf());
            }
            extra_env.push((
                AETHER_LEDGER_PATH_ENV.to_string(),
                lp.to_string_lossy().into_owned(),
            ));
        }
        if let Some(jd) = &self.ctx.job_dir {
            let _ = std::fs::create_dir_all(jd);
            extra_write_dirs.push(jd.clone());
            extra_env.push((
                AETHER_JOB_DIR_ENV.to_string(),
                jd.to_string_lossy().into_owned(),
            ));
        }

        let cmd_cwd = cwd_override
            .as_deref()
            .unwrap_or_else(|| self.ctx.gate.workspace());
        let cmd_is_mutating = is_mutating_shell_cmd(cmd) || cmd.contains("apply_patch");
        let pre_conflicts = {
            let mut watch = self.ctx.file_watch.lock().unwrap();
            let raw_conflicts = watch.check_external_conflicts(self.ctx.gate.workspace());
            if !cmd_is_mutating {
                let reread: HashSet<String> = watch
                    .record_files_from_cmd(self.ctx.gate.workspace(), cmd_cwd, cmd)
                    .into_iter()
                    .collect();
                WorkspaceFileWatch::filter_conflicts_excluding(raw_conflicts, &reread)
            } else {
                raw_conflicts
            }
        };
        let conflict_advisory = format_conflict_advisory(&pre_conflicts);

        match run_shell_supervised_full(
            cmd,
            &self.ctx.gate,
            cwd_override.as_deref(),
            timeout_s,
            self.ctx.sandbox,
            &self.ctx.blobs,
            self.ctx.vault_dir.as_deref(),
            &self.ctx.supervisor,
            effective_cancel,
            self.ctx.exec_status_dir.as_deref(),
            &extra_env,
            &extra_write_dirs,
        )
        .await
        {
            Ok(outcome) => {
                if cmd_is_mutating {
                    let mut watch = self.ctx.file_watch.lock().unwrap();
                    watch.refresh_after_self_mutation(self.ctx.gate.workspace());
                    watch.record_files_from_cmd(self.ctx.gate.workspace(), cmd_cwd, cmd);
                }
                self.capture_shell_ledger(cmd, &outcome.output, outcome.exit_code, outcome.elapsed_ms);
                let final_output = match conflict_advisory {
                    Some(note) => format!("{note}\n{}", outcome.output),
                    None => outcome.output,
                };
                OneOutcome {
                    result: ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: final_output,
                        is_error: outcome.exit_code != 0,
                    },
                    cancelled: false,
                    termination_confirmed: true,
                    termination_scope: CancelScope::NoSubprocess,
                    unconfirmed_reason: None,
                }
            }
            Err(ShellError::Cancelled(scope)) => OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("tool execution cancelled ({scope})"),
                    is_error: true,
                },
                cancelled: true,
                termination_confirmed: true,
                termination_scope: scope,
                unconfirmed_reason: None,
            },
            Err(ShellError::CancelUnconfirmed(reason)) => OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("tool cancellation unconfirmed: {reason}"),
                    is_error: true,
                },
                cancelled: true,
                termination_confirmed: false,
                termination_scope: CancelScope::DirectChildAndPinnedPgid,
                unconfirmed_reason: Some(reason),
            },
            Err(e) => OneOutcome {
                result: ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("exec error: {e}"),
                    is_error: true,
                },
                cancelled: false,
                termination_confirmed: true,
                termination_scope: CancelScope::NoSubprocess,
                unconfirmed_reason: None,
            },
        }
    }

    fn capture_shell_ledger(&self, cmd: &str, output: &str, exit_code: i32, elapsed_ms: u64) {
        let trimmed = cmd.trim();
        let first_word = trimmed.split_whitespace().next().unwrap_or("");
        let is_note_cmd = first_word == "note" || first_word == "note.exe";
        let short_cmd: String = trimmed
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        let out_hash = blake3::hash(output.as_bytes()).to_hex().to_string();

        let mut st = self.ctx.task_state.lock().unwrap();
        if !is_note_cmd {
            if exit_code == 0 {
                if trimmed.contains("apply_patch") {
                    for line in output.lines() {
                        let t = line.trim();
                        if let Some(rel) = t
                            .strip_prefix("M ")
                            .or_else(|| t.strip_prefix("A "))
                            .or_else(|| t.strip_prefix("D "))
                        {
                            let path = rel.trim();
                            if !path.is_empty() {
                                let full = self.ctx.gate.workspace().join(path);
                                let hash = std::fs::read(&full)
                                    .ok()
                                    .map(|b| blake3::hash(&b).to_hex().to_string());
                                if let Some(ref h) = hash {
                                    st.record_changed_file(path.to_string(), h.clone());
                                }
                                st.record_working_target(path.to_string(), None, hash);
                            }
                        }
                    }
                } else if !is_mutating_shell_cmd(trimmed)
                    && !is_read_only_inspection_cmd(trimmed)
                    && elapsed_ms >= 50
                {
                    st.record_verified_fact(
                        format!("{short_cmd} -> exit=0 ({elapsed_ms}ms)"),
                        Some(short_cmd.clone()),
                        Some(out_hash),
                        None,
                        LedgerSource::Harness,
                    );
                }
            } else {
                let first_err = output
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty() && !l.starts_with("[exit="))
                    .map(|l| l.chars().take(160).collect::<String>());
                let reason = match first_err {
                    Some(e) => format!("exit={exit_code}: {e}"),
                    None => format!("exit={exit_code}"),
                };
                st.record_dead_end(
                    short_cmd,
                    Some(reason),
                    Some(out_hash),
                    LedgerSource::Harness,
                );
            }
        }
        if let Some(lp) = &self.ctx.ledger_path {
            if let Ok(merged) = st.save_locked_merge(lp) {
                *st = merged;
            }
        }
    }

    fn exec_patch(&self, call: &ToolCall) -> ToolResult {
        let op: PatchOp = match serde_json::from_value(call.arguments.clone()) {
            Ok(op) => op,
            Err(e) => {
                return ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("invalid patch arguments: {e}"),
                    is_error: true,
                };
            }
        };
        let ws = self.ctx.gate.workspace();
        let is_read_op = matches!(op, PatchOp::Read { .. });
        let op_path = match &op {
            PatchOp::Read { path, .. }
            | PatchOp::Write { path, .. }
            | PatchOp::Replace { path, .. }
            | PatchOp::HashReplace { path, .. } => path.clone(),
        };
        let pre_conflicts = {
            let mut watch = self.ctx.file_watch.lock().unwrap();
            let raw_conflicts = watch.check_external_conflicts(ws);
            if is_read_op {
                let mut reread = HashSet::new();
                if let Ok(resolved) = self.ctx.gate.resolve_path(&op_path, false) {
                    if let Some(key) = watch.workspace_key_for(ws, &resolved) {
                        reread.insert(key);
                    }
                }
                WorkspaceFileWatch::filter_conflicts_excluding(raw_conflicts, &reread)
            } else {
                raw_conflicts
            }
        };
        let conflict_advisory = format_conflict_advisory(&pre_conflicts);
        match apply_patch(&self.ctx.gate, &op, &self.ctx.blobs) {
            Ok(outcome) => {
                if let Ok(resolved) = self.ctx.gate.resolve_path(&op_path, false) {
                    self.ctx.file_watch.lock().unwrap().record_file(ws, &resolved);
                }
                if let Some((path, hash)) = outcome.changed_file {
                    let mut st = self.ctx.task_state.lock().unwrap();
                    st.record_changed_file(path.clone(), hash.clone());
                    st.record_working_target(path, None, Some(hash));
                    if let Some(lp) = &self.ctx.ledger_path {
                        if let Ok(merged) = st.save_locked_merge(lp) {
                            *st = merged;
                        }
                    }
                }
                let final_output = match conflict_advisory {
                    Some(note) => format!("{note}\n{}", outcome.output),
                    None => outcome.output,
                };
                ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: final_output,
                    is_error: false,
                }
            }
            Err(e) => {
                let msg = match conflict_advisory {
                    Some(note) => format!("{note}\npatch error: {e}"),
                    None => format!("patch error: {e}"),
                };
                ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: msg,
                    is_error: true,
                }
            }
        }
    }

    fn exec_ctx(&self, call: &ToolCall) -> ToolResult {
        let op: CtxOp = match serde_json::from_value(call.arguments.clone()) {
            Ok(op) => op,
            Err(e) => {
                return ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: format!("invalid ctx arguments: {e}"),
                    is_error: true,
                };
            }
        };
        match op {
            CtxOp::Checkpoint { label } => {
                let mut tree = self.ctx.tree.lock().unwrap();
                match tree.checkpoint(label.clone()) {
                    Ok(id) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("checkpoint '{label}' created at node {id}"),
                        is_error: false,
                    },
                    Err(e) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("checkpoint error: {e}"),
                        is_error: true,
                    },
                }
            }
            CtxOp::Rewind { target, note } => {
                let mut tree = self.ctx.tree.lock().unwrap();
                match tree.rewind(&target, note) {
                    Ok(id) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("rewound to ancestor '{target}', new branch head {id}"),
                        is_error: false,
                    },
                    Err(e) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("rewind error: {e}"),
                        is_error: true,
                    },
                }
            }
            CtxOp::Mask { node_id } => {
                let mut tree = self.ctx.tree.lock().unwrap();
                match tree.mask_node(&node_id, true) {
                    Ok(()) => {
                        let epoch = tree.bump_compact_epoch();
                        ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            output: format!("node {node_id} masked (compact_epoch={epoch})"),
                            is_error: false,
                        }
                    }
                    Err(e) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("mask error: {e}"),
                        is_error: true,
                    },
                }
            }
            CtxOp::InspectBlob { blob, start_line } => {
                let limit = match parse_optional_usize_arg(
                    call.arguments.get("max_lines"),
                    "max_lines",
                    Some(120),
                ) {
                    Ok(v) => v,
                    Err(msg) => {
                        return ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            output: msg,
                            is_error: true,
                        };
                    }
                };
                match self
                    .ctx
                    .blobs
                    .read_slice_unbounded(&blob, start_line.unwrap_or(1), limit)
                {
                    Ok(text) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: text,
                        is_error: false,
                    },
                    Err(e) => ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        output: format!("inspect_blob error: {e}"),
                        is_error: true,
                    },
                }
            }
            CtxOp::Status => {
                let tree = self.ctx.tree.lock().unwrap();
                let rendered = tree.render_tree();
                ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: rendered,
                    is_error: false,
                }
            }
        }
    }
}

fn is_receipt_eligible_call(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "ctx" => false,
        "patch" => call.arguments.get("op").and_then(Value::as_str) != Some("read"),
        "exec" | "sh" => call
            .arguments
            .get("cmd")
            .and_then(Value::as_str)
            .map(is_mutating_shell_cmd)
            .unwrap_or(true),
        _ => true,
    }
}

fn requires_approval(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "exec" | "sh" => true,
        "patch" => call.arguments.get("op").and_then(Value::as_str) != Some("read"),
        _ => false,
    }
}

fn can_parallelize(gate: &PolicyGate, calls: &[ToolCall]) -> bool {
    let mut write_paths: HashSet<PathBuf> = HashSet::new();
    let mut read_paths: HashSet<PathBuf> = HashSet::new();
    let mut has_mutating_sh = false;

    for c in calls {
        match c.name.as_str() {
            "ctx" => return false,
            "patch" => {
                let op = c.arguments.get("op").and_then(Value::as_str).unwrap_or("");
                let raw_path = c.arguments.get("path").and_then(Value::as_str).unwrap_or("");
                let Ok(resolved) = gate.resolve_path(raw_path, op != "read") else {
                    return false;
                };
                if op == "read" {
                    if write_paths.contains(&resolved) {
                        return false;
                    }
                    read_paths.insert(resolved);
                } else {
                    if read_paths.contains(&resolved) || !write_paths.insert(resolved) {
                        return false;
                    }
                }
            }
            "exec" | "sh" => {
                let mutating = c
                    .arguments
                    .get("cmd")
                    .and_then(Value::as_str)
                    .map(is_mutating_shell_cmd)
                    .unwrap_or(true);
                if mutating {
                    has_mutating_sh = true;
                }
            }
            _ => return false,
        }
    }
    if has_mutating_sh && calls.len() > 1 {
        return false;
    }
    if !write_paths.is_empty() && calls.iter().any(|c| c.name == "sh" || c.name == "exec") {
        return false;
    }
    true
}

fn parse_optional_u64_arg(
    raw: Option<&Value>,
    field: &str,
    default: Option<u64>,
) -> Result<Option<u64>, String> {
    let Some(val) = raw else {
        return Ok(default);
    };
    let err = || {
        format!("invalid {field}: expected positive integer, 0, null, or \"unlimited\"")
    };
    match val {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let Some(u) = n.as_u64() else {
                return Err(err());
            };
            Ok(if u == 0 { None } else { Some(u) })
        }
        Value::String(s) => {
            let norm = s.trim().to_ascii_lowercase();
            match norm.as_str() {
                "0" | "unlimited" | "none" | "inf" | "infinity" => Ok(None),
                _ => match s.trim().parse::<u64>() {
                    Ok(v) if v > 0 => Ok(Some(v)),
                    _ => Err(err()),
                },
            }
        }
        _ => Err(err()),
    }
}

fn parse_optional_usize_arg(
    raw: Option<&Value>,
    field: &str,
    default: Option<usize>,
) -> Result<Option<usize>, String> {
    match parse_optional_u64_arg(raw, field, default.map(|d| d as u64))? {
        None => Ok(None),
        Some(v) => usize::try_from(v)
            .map(Some)
            .map_err(|_| format!("invalid {field}: value exceeds usize::MAX")),
    }
}

pub(crate) fn is_read_only_inspection_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut saw_segment = false;
    for raw_seg in trimmed.split(&['|', ';', '\n'][..]) {
        for sub_seg in raw_seg.split("&&") {
            for seg in sub_seg.split("||") {
                let mut words = seg
                    .split_whitespace()
                    .skip_while(|w| w.contains('=') && !w.starts_with('-') && !w.starts_with('/'));
                let Some(first) = words.next() else {
                    continue;
                };
                saw_segment = true;
                let base = first.rsplit('/').next().unwrap_or(first);
                let base = base.strip_suffix(".exe").unwrap_or(base);
                let is_reader = match base {
                    "cat" | "head" | "tail" | "sed" | "awk" | "gawk" | "grep" | "egrep"
                    | "fgrep" | "rg" | "ag" | "ls" | "ll" | "la" | "dir" | "find" | "fd"
                    | "wc" | "pwd" | "echo" | "printf" | "stat" | "file" | "which" | "where"
                    | "type" | "readlink" | "realpath" | "dirname" | "basename" | "tree"
                    | "cut" | "sort" | "uniq" | "tr" | "diff" | "less" | "more" | "nl" | "od"
                    | "xxd" | "hexdump" | "strings" | "uname" | "env" | "printenv" | "whoami"
                    | "id" | "date" | "true" | "false" | "cd" => true,
                    "git" => {
                        let sub = words
                            .find(|w| !w.starts_with('-'))
                            .unwrap_or("");
                        matches!(
                            sub,
                            "status"
                                | "diff"
                                | "log"
                                | "show"
                                | "rev-parse"
                                | "branch"
                                | "ls-files"
                                | "ls-tree"
                                | "cat-file"
                                | "describe"
                        )
                    }
                    _ => false,
                };
                if !is_reader {
                    return false;
                }
            }
        }
    }
    saw_segment
}

#[cfg(test)]
mod ledger_filter_tests {
    use super::is_read_only_inspection_cmd;

    #[test]
    fn filters_pure_read_inspection_commands_from_verified_facts() {
        for noisy in [
            "ls -la src/",
            "cat Cargo.toml",
            "sed -n '1,40p' src/main.rs",
            "grep -rn foo crates/ | head -n 20",
            "rg -n bar src && wc -l src/lib.rs",
            "git status --short",
            "git diff --stat",
            "cd /tmp && find . -maxdepth 2",
        ] {
            assert!(is_read_only_inspection_cmd(noisy), "must filter read noise: {noisy}");
        }
        for signal in [
            "cargo test -p aether-cli",
            "pytest tests/unit",
            "npm run build",
            "node tools/qa/verify.mjs",
            "python3 scripts/check.py",
        ] {
            assert!(!is_read_only_inspection_cmd(signal), "must keep verification command: {signal}");
        }
    }
}
