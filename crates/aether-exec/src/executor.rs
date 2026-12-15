use crate::hooks::HookRunner;
use crate::patch::{apply_patch, PatchOp};
use crate::policy::{is_mutating_shell_cmd, PolicyGate, SandboxPolicy};
use crate::sandbox::SandboxConfig;
use crate::shell::run_shell;
use aether_core::{
    BlobStore, SessionTree, TaskState, ToolCall, ToolReceipt, ToolReceiptLedger, ToolResult,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::JoinSet;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CtxOp {
    Checkpoint { label: String },
    Rewind { target: String, note: String },
    Mask { node_id: String },
    InspectBlob {
        blob: String,
        start_line: Option<usize>,
        max_lines: Option<usize>,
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
        Self {
            gate: PolicyGate::new(workspace, policy),
            sandbox,
            hooks,
            blobs,
            tree: Mutex::new(tree),
            ledger: Mutex::new(ledger),
            task_state: Mutex::new(task_state),
            turn_id: Mutex::new("turn_1".into()),
            attempt_id: Mutex::new(attempt_id),
            call_seq: AtomicU64::new(0),
        }
    }

    pub fn set_turn_attempt(&self, turn_id: &str, attempt_id: &str) {
        *self.turn_id.lock().unwrap() = turn_id.to_string();
        *self.attempt_id.lock().unwrap() = attempt_id.to_string();
        self.call_seq.store(0, Ordering::SeqCst);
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
        let turn_id = self.ctx.turn_id.lock().unwrap().clone();
        let seq = self.ctx.call_seq.fetch_add(1, Ordering::SeqCst);
        let receipt_key = ToolReceiptLedger::compute_key(&turn_id, &call.name, &call.arguments, seq);
        let is_receipt_eligible = is_receipt_eligible_call(&call);

        if is_receipt_eligible {
            if let Some(hit) = self.ctx.ledger.lock().unwrap().lookup(&receipt_key).cloned() {
                let mut res = hit.result;
                res.tool_call_id = call.id;
                return res;
            }
        }

        let hook_payload = serde_json::json!({
            "phase": "pre_tool",
            "tool": call.name,
            "arguments": call.arguments,
        });
        if let Err(e) = self.ctx.hooks.run_pre(&hook_payload).await {
            return ToolResult {
                tool_call_id: call.id,
                name: call.name,
                output: format!("blocked by pre_tool hook: {e}"),
                is_error: true,
            };
        }

        let result = self.dispatch_raw(&call).await;

        let post_payload = serde_json::json!({
            "phase": "post_tool",
            "tool": call.name,
            "is_error": result.is_error,
        });
        if let Err(e) = self.ctx.hooks.run_post(&post_payload).await {
            return ToolResult {
                tool_call_id: call.id,
                name: call.name,
                output: format!("blocked by post_tool hook: {e}\n{}", result.output),
                is_error: true,
            };
        }

        if is_receipt_eligible && !result.is_error {
            let attempt_id = self.ctx.attempt_id.lock().unwrap().clone();
            let _ = self.ctx.ledger.lock().unwrap().record(ToolReceipt {
                key: receipt_key,
                attempt_id,
                tool_name: call.name.clone(),
                result: result.clone(),
            });
        }

        result
    }

    pub async fn execute_batch(&self, calls: Vec<ToolCall>) -> Vec<ToolResult> {
        if calls.len() <= 1 || !can_parallelize(&self.ctx.gate, &calls) {
            let mut out = Vec::with_capacity(calls.len());
            for c in calls {
                out.push(self.execute_one(c).await);
            }
            return out;
        }

        let total = calls.len();
        let meta: Vec<(String, String)> = calls
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();

        let mut set = JoinSet::new();
        for (idx, call) in calls.into_iter().enumerate() {
            let exec = Self {
                ctx: self.ctx.clone(),
            };
            set.spawn(async move {
                let res = exec.execute_one(call).await;
                (idx, res)
            });
        }

        let mut slots: Vec<Option<ToolResult>> = vec![None; total];
        while let Some(joined) = set.join_next().await {
            if let Ok((idx, res)) = joined {
                if idx < slots.len() {
                    slots[idx] = Some(res);
                }
            }
        }

        slots
            .into_iter()
            .enumerate()
            .map(|(idx, slot)| {
                slot.unwrap_or_else(|| ToolResult {
                    tool_call_id: meta[idx].0.clone(),
                    name: meta[idx].1.clone(),
                    output: "tool execution task aborted".into(),
                    is_error: true,
                })
            })
            .collect()
    }

    async fn dispatch_raw(&self, call: &ToolCall) -> ToolResult {
        match call.name.as_str() {
            "sh" => self.exec_sh(call).await,
            "patch" => self.exec_patch(call),
            "ctx" => self.exec_ctx(call),
            other => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: format!("unknown tool: {other}"),
                is_error: true,
            },
        }
    }

    async fn exec_sh(&self, call: &ToolCall) -> ToolResult {
        let cmd = match call.arguments.get("cmd").and_then(Value::as_str) {
            Some(c) if !c.trim().is_empty() => c,
            _ => {
                return ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: "missing required string field: cmd".into(),
                    is_error: true,
                };
            }
        };
        let timeout_s = call
            .arguments
            .get("timeout_s")
            .and_then(Value::as_u64)
            .unwrap_or(60)
            .clamp(1, 3600);

        match run_shell(cmd, &self.ctx.gate, timeout_s, self.ctx.sandbox, &self.ctx.blobs).await {
            Ok(outcome) => {
                if outcome.exit_code == 0 && (cmd.contains("cargo test") || cmd.contains("cargo check")) {
                    let mut st = self.ctx.task_state.lock().unwrap();
                    st.record_verification(format!("{cmd}: exit=0 ({}ms)", outcome.elapsed_ms));
                }
                ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: outcome.output,
                    is_error: outcome.exit_code != 0,
                }
            }
            Err(e) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: format!("sh error: {e}"),
                is_error: true,
            },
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
        match apply_patch(&self.ctx.gate, &op, &self.ctx.blobs) {
            Ok(outcome) => {
                if let Some((path, hash)) = outcome.changed_file {
                    self.ctx
                        .task_state
                        .lock()
                        .unwrap()
                        .record_changed_file(path, hash);
                }
                ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    output: outcome.output,
                    is_error: false,
                }
            }
            Err(e) => ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                output: format!("patch error: {e}"),
                is_error: true,
            },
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
            CtxOp::InspectBlob {
                blob,
                start_line,
                max_lines,
            } => {
                let clamped = max_lines.unwrap_or(120).clamp(1, 400);
                match self
                    .ctx
                    .blobs
                    .read_slice(&blob, start_line.unwrap_or(1), clamped)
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
        _ => true,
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
            "sh" => {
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
    if !write_paths.is_empty() && calls.iter().any(|c| c.name == "sh") {
        return false;
    }
    true
}
