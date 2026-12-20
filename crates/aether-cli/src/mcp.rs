use crate::loop_guard::{call_signature, StaleRepeat};
use aether_core::{builtin_tools, ToolCall};
use aether_exec::{
    exec_cmd_key, is_mutating_shell_cmd, read_exec_statuses, unix_ms_now, ExecContext,
    ExecStatusRecord, SandboxPolicy, ToolExecutor, EXEC_STATUS_DIR_ENV,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex, RwLock};
use tokio::task::JoinSet;

pub const CLAUDE_WRAP_SYSTEM_PROMPT: &str = "\
You are Aether, an autonomous software and systems engineer. Act directly with minimal preamble.

Tool:
- mcp__aether__exec(cmd, cwd?, timeout_s?): Run workspace shell commands and pipelines. `apply_patch` is pre-installed on PATH for atomic Codex (`*** Begin Patch`) or unified diffs via stdin. Large raw outputs are folded into previews; read the full output from the overflow log path in the fold header using `mcp__aether__exec`.

Rules:
- Use only `mcp__aether__exec`. Batch independent read-only calls in parallel when helpful.
- Verify deliverables, required outputs, and tests before finishing.
- Do not delete build caches such as `.bench-target` after passing tests.
- Keep final responses concise.";

pub const STALE_HINT: &str = "[aether] identical command and output seen 3+ times in a row; the state is not changing, so try a different approach instead of re-running it.";

const EXEC_HEARTBEAT: Duration = Duration::from_secs(30);
const CONTEXT_ADVISORY_TOKENS: u64 = 180_000;
const CMD_DISPLAY_MAX: usize = 80;
const FAILURE_REASON_MAX: usize = 300;

const FOLD_MAX_LINES_DEFAULT: &str = "1000";
const FOLD_MAX_CHARS_DEFAULT: &str = "49152";

#[derive(Debug, Deserialize)]
struct McpRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct McpResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<McpErrorObj>,
}

#[derive(Debug, Serialize)]
struct McpErrorObj {
    code: i32,
    message: String,
}

impl McpResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(McpErrorObj {
                code,
                message: message.into(),
            }),
        }
    }
}

type InflightMap = HashMap<Value, watch::Sender<bool>>;

pub async fn run_mcp_tools_server(exec_ctx: Arc<ExecContext>) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_mcp_streams(stdin, stdout, exec_ctx).await
}

pub async fn serve_mcp_streams<R, W>(
    reader: R,
    mut writer: W,
    exec_ctx: Arc<ExecContext>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let executor = Arc::new(ToolExecutor::new(exec_ctx));
    let exec_lock = Arc::new(RwLock::new(()));
    let inflight: Arc<Mutex<InflightMap>> = Arc::new(Mutex::new(HashMap::new()));
    let stale: Arc<StdMutex<StaleRepeat>> = Arc::new(StdMutex::new(StaleRepeat::default()));
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<McpResponse>();

    let writer_fut = async move {
        while let Some(resp) = resp_rx.recv().await {
            write_json_line(&mut writer, &resp).await?;
        }
        Ok::<(), String>(())
    };

    let reader_fut = async move {
        let mut lines = BufReader::new(reader).lines();
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut read_err: Option<String> = None;
        loop {
            while tasks.try_join_next().is_some() {}
            let next = tokio::select! {
                line = lines.next_line() => line,
                _ = resp_tx.closed() => break,
            };
            let line = match next {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req: McpRequest = match serde_json::from_str(trimmed) {
                Ok(r) => r,
                Err(e) => {
                    let _ = resp_tx.send(McpResponse::err(
                        Value::Null,
                        -32700,
                        format!("parse error: {e}"),
                    ));
                    continue;
                }
            };
            let Some(id) = req.id else {
                if req.method == "notifications/cancelled" {
                    if let Some(target) = req.params.get("requestId") {
                        if let Some(tx) = inflight.lock().await.get(target) {
                            let _ = tx.send(true);
                        }
                    }
                }
                continue;
            };
            if req.method != "tools/call" {
                let _ = resp_tx.send(dispatch_mcp_request(id, &req.method, &executor));
                continue;
            }
            let raw_name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let tool_name = raw_name.strip_prefix("mcp__aether__").unwrap_or(raw_name);
            if tool_name.is_empty() {
                let _ = resp_tx.send(McpResponse::err(id, -32602, "missing params.name"));
                continue;
            }
            let arguments = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mutating = is_mutating_call(tool_name, &arguments);
            let call = ToolCall {
                id: format!("mcp_{}", id),
                name: tool_name.to_string(),
                arguments,
            };
            let (cancel_tx, cancel_rx) = watch::channel(false);
            inflight.lock().await.insert(id.clone(), cancel_tx);
            let (queued_tx, queued_rx) = oneshot::channel();
            let job = ToolCallJob {
                id,
                call,
                mutating,
                cancel_rx,
                queued: queued_tx,
            };
            tasks.spawn(run_tool_call_job(
                job,
                executor.clone(),
                exec_lock.clone(),
                inflight.clone(),
                stale.clone(),
                resp_tx.clone(),
            ));
            let _ = queued_rx.await;
        }
        if resp_tx.is_closed() {
            for tx in inflight.lock().await.values() {
                let _ = tx.send(true);
            }
        }
        while tasks.join_next().await.is_some() {}
        match read_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    };

    let (read_res, write_res) = tokio::join!(reader_fut, writer_fut);
    write_res?;
    read_res
}

struct ToolCallJob {
    id: Value,
    call: ToolCall,
    mutating: bool,
    cancel_rx: watch::Receiver<bool>,
    queued: oneshot::Sender<()>,
}

fn is_mutating_call(tool_name: &str, arguments: &Value) -> bool {
    match tool_name {
        "exec" | "sh" => arguments
            .get("cmd")
            .and_then(|v| v.as_str())
            .map(is_mutating_shell_cmd)
            .unwrap_or(true),
        _ => true,
    }
}

async fn enqueue_in_order<F: Future>(
    fut: F,
    queued: &mut Option<oneshot::Sender<()>>,
) -> F::Output {
    let mut fut = Box::pin(fut);
    std::future::poll_fn(|cx| {
        let polled = fut.as_mut().poll(cx);
        if let Some(tx) = queued.take() {
            let _ = tx.send(());
        }
        polled
    })
    .await
}

async fn wait_cancelled(mut rx: watch::Receiver<bool>) {
    let outcome = rx.wait_for(|v| *v).await.map(|_| ());
    if outcome.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn finish_tool_call(
    id: Value,
    payload: Value,
    inflight: &Mutex<InflightMap>,
    resp_tx: &mpsc::UnboundedSender<McpResponse>,
) {
    inflight.lock().await.remove(&id);
    let _ = resp_tx.send(McpResponse::ok(id, payload));
}

fn observe_stale(stale: &StdMutex<StaleRepeat>, call_sig: &str, output: &str) -> bool {
    let mut guard = stale.lock().unwrap_or_else(|e| e.into_inner());
    guard.observe(call_sig, output)
}

async fn run_tool_call_job(
    job: ToolCallJob,
    executor: Arc<ToolExecutor>,
    exec_lock: Arc<RwLock<()>>,
    inflight: Arc<Mutex<InflightMap>>,
    stale: Arc<StdMutex<StaleRepeat>>,
    resp_tx: mpsc::UnboundedSender<McpResponse>,
) {
    let ToolCallJob {
        id,
        call,
        mutating,
        cancel_rx,
        queued,
    } = job;
    let mut queued = Some(queued);
    let held = {
        let acquire = async {
            let guard: Box<dyn Send> = if mutating {
                Box::new(enqueue_in_order(exec_lock.clone().write_owned(), &mut queued).await)
            } else {
                Box::new(enqueue_in_order(exec_lock.clone().read_owned(), &mut queued).await)
            };
            guard
        };
        tokio::select! {
            guard = acquire => Some(guard),
            _ = wait_cancelled(cancel_rx.clone()) => None,
        }
    };
    if let Some(tx) = queued.take() {
        let _ = tx.send(());
    }
    match held {
        Some(_guard) => {
            let call_sig = call_signature(&call.name, &call.arguments);
            let cancel_probe = cancel_rx.clone();
            let res = executor
                .execute_one_with_cancel(call, Some(cancel_rx))
                .await;
            let mut output = res.output;
            let cancelled = *cancel_probe.borrow();
            if !cancelled && observe_stale(&stale, &call_sig, &output) {
                output.push('\n');
                output.push_str(STALE_HINT);
            }
            let payload = json!({
                "content": [{ "type": "text", "text": output }],
                "isError": res.is_error
            });
            finish_tool_call(id, payload, &inflight, &resp_tx).await;
        }
        None => {
            let payload = json!({
                "content": [{ "type": "text", "text": "tool execution cancelled before start" }],
                "isError": true
            });
            finish_tool_call(id, payload, &inflight, &resp_tx).await;
        }
    }
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), String> {
    let encoded = serde_json::to_string(value).map_err(|e| e.to_string())?;
    writer
        .write_all(encoded.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(b"\n").await.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
}

fn dispatch_mcp_request(id: Value, method: &str, executor: &ToolExecutor) -> McpResponse {
    match method {
        "initialize" => McpResponse::ok(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "aether",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => McpResponse::ok(id, json!({})),
        "tools/list" => {
            let read_only = executor.context().gate.policy() == SandboxPolicy::ReadOnly;
            let tools: Vec<Value> = builtin_tools()
                .into_iter()
                .map(|t| {
                    let mut tool = json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.parameters,
                        "_meta": { "anthropic/alwaysLoad": true }
                    });
                    if read_only {
                        tool["annotations"] = json!({ "readOnlyHint": true });
                    }
                    tool
                })
                .collect();
            McpResponse::ok(id, json!({ "tools": tools }))
        }
        _ => McpResponse::err(id, -32601, format!("method not found: {method}")),
    }
}

const DISALLOWED_PASSTHROUGH_FLAGS: [&str; 2] = [
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
];

pub fn filter_claude_passthrough(args: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let lower = arg.to_ascii_lowercase();
        if lower == "--permission-mode" {
            iter.next();
            continue;
        }
        if lower.starts_with("--permission-mode=") {
            continue;
        }
        let is_bypass_flag = DISALLOWED_PASSTHROUGH_FLAGS
            .iter()
            .any(|flag| lower == *flag || lower.starts_with(&format!("{flag}=")));
        if is_bypass_flag || lower == "bypasspermissions" {
            continue;
        }
        kept.push(arg.clone());
    }
    kept
}

pub fn build_wrap_claude_args(
    model: &str,
    effort: &str,
    mcp_cfg_str: &str,
    resume: Option<&str>,
    passthrough: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--model".to_string(),
        model.to_string(),
        "--effort".to_string(),
        effort.to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--strict-mcp-config".to_string(),
        "--disable-slash-commands".to_string(),
        "--no-chrome".to_string(),
    ];
    match resume {
        Some(session_id) => {
            args.push("--resume".to_string());
            args.push(session_id.to_string());
        }
        None => args.push("--no-session-persistence".to_string()),
    }
    args.extend([
        "--tools".to_string(),
        String::new(),
        "--mcp-config".to_string(),
        mcp_cfg_str.to_string(),
        "--allowedTools".to_string(),
        "mcp__aether__exec".to_string(),
        "--system-prompt".to_string(),
        CLAUDE_WRAP_SYSTEM_PROMPT.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
    ]);
    args.extend(filter_claude_passthrough(passthrough));
    args
}

fn resolve_fold_env(parent: Option<String>, default: &str) -> String {
    parent
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn build_mcp_config(
    exe: &str,
    workspace: &str,
    sandbox_name: &str,
    sandbox_policy_name: &str,
    sh_timeout: u64,
    operator_args: &[String],
    status_dir: Option<&Path>,
) -> Value {
    let mut server_args = vec![
        "mcp-tools".to_string(),
        "--workspace".to_string(),
        workspace.to_string(),
        "--sandbox".to_string(),
        sandbox_name.to_string(),
        "--sandbox-policy".to_string(),
        sandbox_policy_name.to_string(),
        "--sh-timeout".to_string(),
        sh_timeout.to_string(),
    ];
    server_args.extend(operator_args.iter().cloned());
    let mut cfg = json!({
        "mcpServers": {
            "aether": {
                "command": exe,
                "args": server_args,
                "alwaysLoad": true,
                "env": {
                    "AETHER_FOLD_MAX_LINES": resolve_fold_env(
                        std::env::var("AETHER_FOLD_MAX_LINES").ok(),
                        FOLD_MAX_LINES_DEFAULT,
                    ),
                    "AETHER_FOLD_MAX_CHARS": resolve_fold_env(
                        std::env::var("AETHER_FOLD_MAX_CHARS").ok(),
                        FOLD_MAX_CHARS_DEFAULT,
                    )
                }
            }
        }
    });
    if let Some(dir) = status_dir {
        cfg["mcpServers"]["aether"]["env"][EXEC_STATUS_DIR_ENV] = json!(dir.to_string_lossy());
    }
    cfg
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct UsageTally {
    input: u64,
    cache_create: u64,
    cache_read: u64,
    output: u64,
}

impl UsageTally {
    fn from_usage(usage: &Value) -> Self {
        let field = |key: &str| usage.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
        Self {
            input: field("input_tokens"),
            cache_create: field("cache_creation_input_tokens"),
            cache_read: field("cache_read_input_tokens"),
            output: field("output_tokens"),
        }
    }

    fn add(&mut self, other: &UsageTally) {
        self.input += other.input;
        self.cache_create += other.cache_create;
        self.cache_read += other.cache_read;
        self.output += other.output;
    }

    fn merge_max(&mut self, other: &UsageTally) {
        self.input = self.input.max(other.input);
        self.cache_create = self.cache_create.max(other.cache_create);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.output = self.output.max(other.output);
    }

    fn total_in(&self) -> u64 {
        self.input + self.cache_create + self.cache_read
    }

    fn shown(&self) -> (u64, u64, u64) {
        (self.total_in(), self.cache_read, self.output)
    }
}

#[derive(Debug, Default)]
struct StreamProgress {
    user_events: u64,
    per_message: HashMap<String, UsageTally>,
    anonymous: UsageTally,
    active_message: Option<String>,
    saw_stream_event: bool,
    running: HashMap<String, (String, Instant)>,
    running_keys: HashMap<String, String>,
    latest_ctx: Option<u64>,
    context_advised: bool,
    final_result: Option<Value>,
}

fn is_top_level(event: &Value) -> bool {
    event
        .get("parent_tool_use_id")
        .is_none_or(|v| v.is_null())
}

fn content_blocks(event: &Value) -> &[Value] {
    event
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn tool_result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{kept}...")
}

fn one_line_command(cmd: &str) -> String {
    truncate_chars(
        &collapse_whitespace(&redact_secrets(cmd)),
        CMD_DISPLAY_MAX,
    )
}

impl StreamProgress {
    fn turns(&self) -> u64 {
        1 + self.user_events
    }

    fn totals(&self) -> UsageTally {
        let mut sum = self.anonymous;
        for tally in self.per_message.values() {
            sum.add(tally);
        }
        sum
    }

    fn merge_message(&mut self, id: &str, tally: UsageTally) -> bool {
        match self.per_message.entry(id.to_string()) {
            Entry::Vacant(slot) => {
                slot.insert(tally);
                true
            }
            Entry::Occupied(mut slot) => {
                slot.get_mut().merge_max(&tally);
                false
            }
        }
    }

    fn running_lines(&self, older_than: Duration, statuses: &[ExecStatusRecord]) -> Vec<String> {
        let mut active: Vec<(&String, &(String, Instant))> = self
            .running
            .iter()
            .filter(|(_, (_, started))| started.elapsed() >= older_than)
            .collect();
        active.sort_by_key(|(_, (_, started))| *started);
        let mut order: Vec<usize> = (0..statuses.len()).collect();
        order.sort_by_key(|&i| statuses[i].started_unix_ms);
        let mut used = vec![false; statuses.len()];
        let now_ms = unix_ms_now();
        active
            .into_iter()
            .map(|(id, (cmd, started))| {
                let elapsed = started.elapsed().as_secs();
                let matched = self.running_keys.get(id).and_then(|key| {
                    order
                        .iter()
                        .copied()
                        .find(|&i| !used[i] && statuses[i].cmd_key == *key)
                });
                match matched {
                    Some(i) => {
                        used[i] = true;
                        let rec = &statuses[i];
                        let output = match rec.last_output_unix_ms {
                            Some(at) => format!("last output {}s ago", now_ms.saturating_sub(at) / 1000),
                            None => "no output yet".to_string(),
                        };
                        format!(
                            "[aether wrap-claude] exec {} {elapsed}s ({output}): {cmd}",
                            rec.phase.as_str()
                        )
                    }
                    None => format!("[aether wrap-claude] exec running {elapsed}s: {cmd}"),
                }
            })
            .collect()
    }

    fn note_context(&mut self, tally: &UsageTally) -> Vec<String> {
        let ctx = tally.total_in();
        if ctx == 0 {
            return Vec::new();
        }
        self.latest_ctx = Some(ctx);
        if ctx < CONTEXT_ADVISORY_TOKENS {
            self.context_advised = false;
            return Vec::new();
        }
        if self.context_advised {
            return Vec::new();
        }
        self.context_advised = true;
        vec![context_advisory_line(ctx)]
    }

    fn message_tally(&self, id: Option<&str>, fallback: UsageTally) -> UsageTally {
        id.and_then(|mid| self.per_message.get(mid).copied())
            .unwrap_or(fallback)
    }

    fn observe(&mut self, line: &str, wall_s: f64) -> Result<Vec<String>, String> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Ok(Vec::new());
        };
        match event.get("type").and_then(|v| v.as_str()) {
            Some("system") => {
                if event.get("subtype").and_then(|v| v.as_str()) == Some("init") {
                    check_mcp_init(&event)?;
                }
                Ok(Vec::new())
            }
            Some("stream_event") => Ok(self.observe_stream_event(&event, wall_s)),
            Some("assistant") => Ok(self.observe_assistant(&event, wall_s)),
            Some("user") => Ok(self.observe_user(&event)),
            Some("result") => {
                let warnings = self.drift_warning(&event);
                self.final_result = Some(event);
                Ok(warnings)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn observe_stream_event(&mut self, event: &Value, wall_s: f64) -> Vec<String> {
        self.saw_stream_event = true;
        if !is_top_level(event) {
            return Vec::new();
        }
        let Some(inner) = event.get("event") else {
            return Vec::new();
        };
        match inner.get("type").and_then(|v| v.as_str()) {
            Some("message_start") => {
                let message = inner.get("message");
                let tally = message
                    .and_then(|m| m.get("usage"))
                    .map(UsageTally::from_usage)
                    .unwrap_or_default();
                let id = message
                    .and_then(|m| m.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("stream-anon-{}", self.per_message.len()));
                self.merge_message(&id, tally);
                let merged = self.message_tally(Some(&id), tally);
                self.active_message = Some(id);
                self.note_context(&merged)
            }
            Some("message_delta") => {
                let Some(id) = self.active_message.clone() else {
                    return Vec::new();
                };
                let tally = inner
                    .get("usage")
                    .map(UsageTally::from_usage)
                    .unwrap_or_default();
                self.merge_message(&id, tally);
                let merged = self.message_tally(Some(&id), tally);
                let advisory = self.note_context(&merged);
                let mut lines = vec![wrap_progress_line(
                    self.turns(),
                    &self.totals(),
                    self.latest_ctx,
                    wall_s,
                    true,
                )];
                lines.extend(advisory);
                lines
            }
            _ => Vec::new(),
        }
    }

    fn observe_assistant(&mut self, event: &Value, wall_s: f64) -> Vec<String> {
        if !is_top_level(event) {
            return Vec::new();
        }
        let message = event.get("message");
        let tally = message
            .and_then(|m| m.get("usage"))
            .map(UsageTally::from_usage)
            .unwrap_or_default();
        let message_id = message.and_then(|m| m.get("id")).and_then(|v| v.as_str());
        for block in content_blocks(event) {
            self.track_tool_use(block);
        }
        let is_new_message = match message_id {
            Some(mid) => self.merge_message(mid, tally),
            None => {
                self.anonymous.add(&tally);
                true
            }
        };
        let merged = self.message_tally(message_id, tally);
        let advisory = self.note_context(&merged);
        if !is_new_message || self.saw_stream_event {
            return advisory;
        }
        let mut lines = vec![wrap_progress_line(
            self.turns(),
            &self.totals(),
            self.latest_ctx,
            wall_s,
            false,
        )];
        lines.extend(advisory);
        lines
    }

    fn track_tool_use(&mut self, block: &Value) {
        if block.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
            return;
        }
        let Some(id) = block.get("id").and_then(|v| v.as_str()) else {
            return;
        };
        if let Some(raw) = block
            .get("input")
            .and_then(|i| i.get("cmd"))
            .and_then(|c| c.as_str())
        {
            self.running_keys
                .entry(id.to_string())
                .or_insert_with(|| exec_cmd_key(raw));
        }
        let label = block
            .get("input")
            .and_then(|i| i.get("cmd"))
            .and_then(|c| c.as_str())
            .or_else(|| block.get("name").and_then(|n| n.as_str()))
            .unwrap_or("exec");
        self.running
            .entry(id.to_string())
            .or_insert_with(|| (one_line_command(label), Instant::now()));
    }

    fn observe_user(&mut self, event: &Value) -> Vec<String> {
        if !is_top_level(event) {
            return Vec::new();
        }
        self.user_events += 1;
        let mut warnings = Vec::new();
        for block in content_blocks(event) {
            if block.get("type").and_then(|v| v.as_str()) != Some("tool_result") {
                continue;
            }
            let tool_use_id = block.get("tool_use_id").and_then(|v| v.as_str());
            if let Some(id) = tool_use_id {
                self.running_keys.remove(id);
            }
            let cmd = tool_use_id
                .and_then(|id| self.running.remove(id))
                .map(|(cmd, _)| cmd);
            if tool_result_text(block).trim_end().ends_with(STALE_HINT) {
                warnings.push(stale_warning_line(cmd.as_deref()));
            }
        }
        warnings
    }

    fn drift_warning(&self, result: &Value) -> Vec<String> {
        if !self.saw_stream_event {
            return Vec::new();
        }
        let Some(usage) = result.get("usage") else {
            return Vec::new();
        };
        let reported = UsageTally::from_usage(usage);
        let live = self.totals();
        if live.shown() == reported.shown() {
            return Vec::new();
        }
        vec![format!(
            "[aether wrap-claude] warning: live counters drifted from result.usage (live in={} cache_read={} out={}; result in={} cache_read={} out={})",
            live.total_in(),
            live.cache_read,
            live.output,
            reported.total_in(),
            reported.cache_read,
            reported.output
        )]
    }
}

fn stale_warning_line(cmd: Option<&str>) -> String {
    format!(
        "[aether wrap-claude] warning: identical output 3+ times in a row for `{}`; it may be stuck or looping",
        cmd.unwrap_or("an exec call")
    )
}

fn check_mcp_init(event: &Value) -> Result<(), String> {
    let Some(servers) = event.get("mcp_servers").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    for server in servers {
        if server.get("name").and_then(|v| v.as_str()) != Some("aether") {
            continue;
        }
        let status = server
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        if status != "connected" {
            return Err(format!(
                "aether MCP server failed to connect (status={status})"
            ));
        }
    }
    Ok(())
}

fn wrap_progress_line(
    turn: u64,
    tally: &UsageTally,
    latest_ctx: Option<u64>,
    wall_s: f64,
    exact: bool,
) -> String {
    let out_op = if exact { "=" } else { ">=" };
    let ctx = latest_ctx.map(|c| format!(" ctx={c}")).unwrap_or_default();
    format!(
        "[aether wrap-claude] turn={turn}{ctx} in={} (cache_read={}) out{out_op}{} wall={wall_s:.1}s",
        tally.total_in(),
        tally.cache_read,
        tally.output
    )
}

fn context_advisory_line(ctx: u64) -> String {
    format!(
        "[aether wrap-claude] advisory: latest-turn context ctx={ctx} crossed {CONTEXT_ADVISORY_TOKENS} tokens; wrap-claude runs outside Aether's native 80k compaction loop, so consider finishing this step and continuing in a fresh session from a short handoff note (or `aether run`)"
    )
}

fn wrap_incomplete_line(signal: &str, turns: u64, tally: &UsageTally, wall_s: f64) -> String {
    format!(
        "[aether wrap-claude] INCOMPLETE signal={signal} turns={turns} in={} (cache_read={}) out={} wall={wall_s:.1}s",
        tally.total_in(),
        tally.cache_read,
        tally.output
    )
}

fn format_wrap_summary(model: &str, result: &Value, wall_s: f64) -> Option<String> {
    let usage = result.get("usage")?;
    let tally = UsageTally::from_usage(usage);
    let cost = result
        .get("total_cost_usd")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let turns = result
        .get("num_turns")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    Some(format!(
        "[aether wrap-claude] model={model} turns={turns} in={} (uncached={}, cache_read={}) out={} cost=${cost:.4} wall={wall_s:.2}s",
        tally.total_in(),
        tally.input + tally.cache_create,
        tally.cache_read,
        tally.output
    ))
}

struct TermSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl TermSignals {
    #[cfg(unix)]
    fn new() -> Result<Self, String> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())
                .map_err(|e| format!("install SIGINT handler: {e}"))?,
            terminate: signal(SignalKind::terminate())
                .map_err(|e| format!("install SIGTERM handler: {e}"))?,
        })
    }

    #[cfg(not(unix))]
    fn new() -> Result<Self, String> {
        Ok(Self {})
    }

    #[cfg(unix)]
    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        }
    }

    #[cfg(not(unix))]
    async fn recv(&mut self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

struct ClaudeRun {
    progress: StreamProgress,
    status: ExitStatus,
    stderr: String,
    wall_s: f64,
}

async fn open_events_file(path: &Path) -> Result<tokio::fs::File, String> {
    tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|e| format!("open events file {}: {e}", path.display()))
}

fn should_tee_event(line: &str) -> bool {
    if !line.contains("content_block_delta") {
        return true;
    }
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return true;
    };
    let noisy = event.get("type").and_then(|v| v.as_str()) == Some("stream_event")
        && event
            .get("event")
            .and_then(|e| e.get("type"))
            .and_then(|t| t.as_str())
            == Some("content_block_delta");
    !noisy
}

async fn tee_event(events: &mut Option<tokio::fs::File>, line: &str) {
    let Some(file) = events.as_mut() else {
        return;
    };
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    let written = file.write_all(&buf).await.is_ok() && file.flush().await.is_ok();
    if !written {
        eprintln!("[aether wrap-claude] warning: events tee write failed; disabling --events");
        *events = None;
    }
}

async fn interrupt_child(
    child: &mut Child,
    signal: &str,
    progress: &StreamProgress,
    t0: Instant,
) -> String {
    eprintln!(
        "{}",
        wrap_incomplete_line(
            signal,
            progress.turns(),
            &progress.totals(),
            t0.elapsed().as_secs_f64()
        )
    );
    let _ = child.kill().await;
    format!("interrupted by {signal} before claude finished")
}

struct ClaudeCall<'a> {
    bin: &'a str,
    args: &'a [String],
    prompt: &'a str,
    cwd: &'a Path,
    events_path: Option<&'a Path>,
    heartbeat: Duration,
    status_dir: Option<&'a Path>,
}

const WINDOWS_CMDLINE_LIMIT: usize = 32_767;
const WINDOWS_CMD_SHIM_LIMIT: usize = 8_191;

fn windows_cmdline_len(bin: &str, args: &[String]) -> usize {
    let quoted = |s: &str| {
        s.encode_utf16().count()
            + s.chars().filter(|c| *c == '"' || *c == '\\').count()
            + 3
    };
    quoted(bin) + args.iter().map(|a| quoted(a)).sum::<usize>()
}

fn check_argv_limit(bin: &str, args: &[String]) -> Result<(), String> {
    let lower = bin.to_ascii_lowercase();
    let via_cmd_shim = lower.ends_with(".cmd") || lower.ends_with(".bat");
    let limit = if via_cmd_shim {
        WINDOWS_CMD_SHIM_LIMIT
    } else {
        WINDOWS_CMDLINE_LIMIT
    };
    let len = windows_cmdline_len(bin, args);
    if len > limit {
        let hint = if via_cmd_shim {
            " (cmd.exe shims such as claude.cmd allow far fewer; install the native claude.exe)"
        } else {
            ""
        };
        return Err(format!(
            "claude command line is ~{len} chars, over the Windows limit of {limit}{hint}; the prompt is already piped via stdin, so shorten the workspace path or trim --claude-arg passthrough flags"
        ));
    }
    Ok(())
}

fn resolve_claude_bin() -> String {
    if cfg!(windows) {
        if let Some(path) = crate::resolve_in_path("claude") {
            return path.to_string_lossy().into_owned();
        }
    }
    "claude".to_string()
}

async fn stream_claude(
    call: ClaudeCall<'_>,
    emit: &mut (dyn FnMut(&str) + Send),
) -> Result<ClaudeRun, String> {
    let ClaudeCall {
        bin,
        args,
        prompt,
        cwd,
        events_path,
        heartbeat,
        status_dir,
    } = call;
    let mut events = match events_path {
        Some(path) => Some(open_events_file(path).await?),
        None => None,
    };
    if cfg!(windows) {
        check_argv_limit(bin, args)?;
    }
    let mut signals = TermSignals::new()?;
    let t0 = Instant::now();
    let mut command = Command::new(bin);
    command
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    let (mut child, _job) = aether_exec::wrap_child_in_kill_on_close_job(&mut command, 0)
        .map_err(|e| format!("failed to spawn `{bin}`: {e}"))?;
    #[cfg(not(windows))]
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to spawn `{bin}`: {e}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "claude stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "claude stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "claude stderr unavailable".to_string())?;

    let prompt_bytes = prompt.as_bytes().to_vec();
    let stdin_task = tokio::spawn(async move {
        let mut stdin = stdin;
        let _ = stdin.write_all(&prompt_bytes).await;
        let _ = stdin.flush().await;
        drop(stdin);
    });

    let stderr_task = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buf);
                    let line = text.trim_end_matches(['\n', '\r']).to_string();
                    if line_tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut progress = StreamProgress::default();
    let period = heartbeat.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            next = line_rx.recv() => {
                let Some(line) = next else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                if should_tee_event(&line) {
                    tee_event(&mut events, &line).await;
                }
                match progress.observe(&line, t0.elapsed().as_secs_f64()) {
                    Ok(messages) => {
                        for message in messages {
                            emit(&message);
                        }
                    }
                    Err(e) => {
                        let _ = child.kill().await;
                        stdin_task.abort();
                        reader_task.abort();
                        return Err(e);
                    }
                }
            }
            _ = ticker.tick() => {
                let statuses = status_dir.map(read_exec_statuses).unwrap_or_default();
                for message in progress.running_lines(period, &statuses) {
                    emit(&message);
                }
            }
            sig = signals.recv() => {
                let msg = interrupt_child(&mut child, sig, &progress, t0).await;
                stdin_task.abort();
                reader_task.abort();
                return Err(msg);
            }
        }
    }

    let status = tokio::select! {
        waited = child.wait() => waited.map_err(|e| format!("wait for claude: {e}"))?,
        sig = signals.recv() => {
            let msg = interrupt_child(&mut child, sig, &progress, t0).await;
            stdin_task.abort();
            return Err(msg);
        }
    };
    stdin_task.abort();
    let _ = reader_task.await;
    let stderr_text = match tokio::time::timeout(Duration::from_secs(5), stderr_task).await {
        Ok(Ok(text)) => text,
        _ => String::new(),
    };
    Ok(ClaudeRun {
        progress,
        status,
        stderr: stderr_text,
        wall_s: t0.elapsed().as_secs_f64(),
    })
}

const REDACTED: &str = "[REDACTED]";
const KNOWN_SECRET_PREFIXES: [&str; 8] = [
    "sk-",
    "ghp_",
    "github_pat_",
    "xox",
    "AKIA",
    "AIza",
    "eyJ",
    "ya29.",
];
const SENSITIVE_KEY_PARTS: [&str; 6] = [
    "token",
    "secret",
    "password",
    "api_key",
    "authorization",
    "cookie",
];
const AUTH_SCHEMES: [&str; 2] = ["bearer", "basic"];
const MIN_PREFIXED_TAIL: usize = 4;
const MIN_OPAQUE_RUN: usize = 32;

fn is_secret_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn is_credential_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '+' | '/' | '=')
}

fn is_pathish_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~')
}

fn starts_with_chars(haystack: &[char], needle: &str) -> bool {
    let mut it = haystack.iter();
    needle.chars().all(|n| it.next() == Some(&n))
}

fn starts_with_ignore_case(haystack: &[char], needle: &str) -> bool {
    let mut it = haystack.iter();
    needle
        .chars()
        .all(|n| it.next().is_some_and(|h| h.eq_ignore_ascii_case(&n)))
}

fn is_sensitive_key(word: &str) -> bool {
    let normalized = word.to_ascii_lowercase().replace('-', "_");
    if normalized.ends_with("tokens") {
        return false;
    }
    SENSITIVE_KEY_PARTS
        .iter()
        .any(|part| normalized.contains(part))
}

fn key_value_span(
    chars: &[char],
    word_start: usize,
    word_end: usize,
    word: &str,
) -> Option<(usize, usize)> {
    let len = chars.len();
    let opener = word_start
        .checked_sub(1)
        .map(|prev| chars[prev])
        .filter(|c| matches!(c, '"' | '\''));
    let mut p = word_end;
    if p < len && matches!(chars[p], '"' | '\'') {
        p += 1;
    }
    while p < len && matches!(chars[p], ' ' | '\t') {
        p += 1;
    }
    if p < len && matches!(chars[p], '=' | ':') {
        p += 1;
    } else if !word.starts_with("--") {
        return None;
    }
    while p < len && matches!(chars[p], ' ' | '\t') {
        p += 1;
    }
    if p >= len || starts_with_chars(&chars[p..], REDACTED) {
        return None;
    }
    let quote = chars[p];
    if quote == '"' || quote == '\'' {
        let start = p + 1;
        let end = chars[start..]
            .iter()
            .position(|c| *c == quote)
            .map_or(len, |n| start + n);
        return (end > start).then_some((start, end));
    }
    let lower = word.to_ascii_lowercase();
    let to_line_end = lower.contains("authorization") || lower.contains("cookie");
    let end = p + chars[p..]
        .iter()
        .take_while(|c| {
            if to_line_end {
                **c != '\n' && **c != '\r' && Some(**c) != opener
            } else {
                !c.is_whitespace() && !matches!(**c, '&' | ',' | ';' | '"' | '\'' | '}' | ']' | ')')
            }
        })
        .count();
    (end > p).then_some((p, end))
}

fn redact_key_values(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if is_key_char(chars[i]) && (i == 0 || !is_key_char(chars[i - 1])) {
            let word_end = i + chars[i..].iter().take_while(|c| is_key_char(**c)).count();
            let word: String = chars[i..word_end].iter().collect();
            if is_sensitive_key(&word) {
                if let Some((start, end)) = key_value_span(&chars, i, word_end, &word) {
                    out.extend(&chars[i..start]);
                    out.push_str(REDACTED);
                    i = end;
                    continue;
                }
            }
            out.push_str(&word);
            i = word_end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn auth_scheme_span(rest: &[char]) -> Option<(usize, usize)> {
    let scheme = AUTH_SCHEMES
        .iter()
        .find(|s| starts_with_ignore_case(rest, s))?;
    let mut p = scheme.len();
    let spaces = rest[p..]
        .iter()
        .take_while(|c| matches!(**c, ' ' | '\t'))
        .count();
    if spaces == 0 {
        return None;
    }
    p += spaces;
    let tail = rest[p..]
        .iter()
        .take_while(|c| is_credential_char(**c))
        .count();
    (tail > 0).then_some((p, p + tail))
}

fn redact_auth_schemes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let at_boundary = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            if let Some((start, end)) = auth_scheme_span(&chars[i..]) {
                out.extend(&chars[i..i + start]);
                out.push_str(REDACTED);
                i += end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn known_prefix_token_len(rest: &[char]) -> Option<usize> {
    let prefix = KNOWN_SECRET_PREFIXES
        .iter()
        .find(|p| starts_with_chars(rest, p))?;
    let prefix_len = prefix.chars().count();
    let tail = rest[prefix_len..]
        .iter()
        .take_while(|c| is_secret_char(**c))
        .count();
    (tail >= MIN_PREFIXED_TAIL).then_some(prefix_len + tail)
}

fn redact_known_prefixes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        let at_boundary = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            if let Some(len) = known_prefix_token_len(&chars[i..]) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn pathish_span(chars: &[char], start: usize, end: usize) -> (usize, usize) {
    let mut left = start;
    while left > 0 && is_pathish_char(chars[left - 1]) {
        left -= 1;
    }
    let mut right = end;
    while right < chars.len() && is_pathish_char(chars[right]) {
        right += 1;
    }
    (left, right)
}

fn redact_opaque_runs(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut span: Option<(usize, bool)> = None;
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_alphanumeric() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let end = i + chars[i..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric())
            .count();
        let run = &chars[i..end];
        let opaque = run.len() >= MIN_OPAQUE_RUN
            && run.iter().any(|c| c.is_ascii_alphabetic())
            && run.iter().any(|c| c.is_ascii_digit());
        let pathlike = opaque
            && match span {
                Some((span_end, pathlike)) if i < span_end => pathlike,
                _ => {
                    let (left, right) = pathish_span(&chars, i, end);
                    let pathlike = chars[left..right].contains(&'/');
                    span = Some((right, pathlike));
                    pathlike
                }
            };
        if opaque && !pathlike {
            out.push_str(REDACTED);
        } else {
            out.extend(run);
        }
        i = end;
    }
    out
}

pub fn redact_secrets(input: &str) -> String {
    let pass = redact_key_values(input);
    let pass = redact_auth_schemes(&pass);
    let pass = redact_known_prefixes(&pass);
    redact_opaque_runs(&pass)
}

fn failure_text(result: Option<&Value>, stderr: &str) -> String {
    if let Some(r) = result {
        let text = r
            .get("result")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let Some(text) = text {
            return text.to_string();
        }
        let errors: Vec<String> = r
            .get("errors")
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(error_item_text).collect())
            .unwrap_or_default();
        if !errors.is_empty() {
            return errors.join("; ");
        }
    }
    let last_line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty());
    match (last_line, result) {
        (Some(line), _) => line.to_string(),
        (None, Some(_)) => "result event carried no error text and stderr was empty".to_string(),
        (None, None) => "no result event and empty stderr".to_string(),
    }
}

fn error_item_text(item: &Value) -> Option<String> {
    let text = match item {
        Value::String(text) => Some(text.as_str()),
        Value::Object(map) => map
            .get("message")
            .or_else(|| map.get("error"))
            .and_then(|v| v.as_str()),
        _ => None,
    };
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn failure_reason(result: Option<&Value>, stderr: &str) -> String {
    let mut meta: Vec<String> = Vec::new();
    if let Some(r) = result {
        if let Some(subtype) = r
            .get("subtype")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            meta.push(format!("subtype={subtype}"));
        }
        if let Some(status) = r.get("api_error_status").filter(|v| !v.is_null()) {
            let shown = match status {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            meta.push(format!("api_status={shown}"));
        }
    }
    let text = failure_text(result, stderr);
    let joined = if meta.is_empty() {
        text
    } else {
        format!("{}: {text}", meta.join(" "))
    };
    truncate_chars(
        &collapse_whitespace(&redact_secrets(&joined)),
        FAILURE_REASON_MAX,
    )
}

struct WrapReport {
    stdout: Vec<String>,
    stderr: Vec<String>,
    outcome: Result<(), String>,
}

fn status_label(status: &ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| status.to_string(), |code| code.to_string())
}

fn render_wrap_result(run: &ClaudeRun, model: &str, json_output: bool) -> WrapReport {
    let result = run.progress.final_result.as_ref();
    let mut report = WrapReport {
        stdout: Vec::new(),
        stderr: Vec::new(),
        outcome: Ok(()),
    };
    if json_output {
        if let Some(r) = result {
            report.stdout.push(r.to_string());
        }
    }
    let reported_error = result
        .and_then(|r| r.get("is_error"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !run.status.success() || reported_error {
        let forwarded = redact_secrets(run.stderr.trim_end());
        if !forwarded.is_empty() {
            report.stderr.push(forwarded);
        }
        report.outcome = Err(format!(
            "claude exited with status {}: {}",
            status_label(&run.status),
            failure_reason(result, &run.stderr)
        ));
        return report;
    }
    let Some(result) = result else {
        report.outcome = Err("claude exited without emitting a result event".to_string());
        return report;
    };
    if !json_output {
        let result_text = result
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        report.stdout.push(result_text.to_string());
        if let Some(summary) = format_wrap_summary(model, result, run.wall_s) {
            report.stderr.push(summary);
        }
    }
    report
}

fn report_wrap_result(run: &ClaudeRun, model: &str, json_output: bool) -> Result<(), String> {
    let report = render_wrap_result(run, model, json_output);
    for line in &report.stdout {
        println!("{line}");
    }
    for line in &report.stderr {
        eprintln!("{line}");
    }
    report.outcome
}

pub struct WrapClaudeOptions<'a> {
    pub prompt: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub workspace: &'a Path,
    pub sandbox_name: &'a str,
    pub sandbox_policy_name: &'a str,
    pub json_output: bool,
    pub sh_timeout: u64,
    pub events_path: Option<&'a Path>,
    pub resume: Option<&'a str>,
    pub claude_args: &'a [String],
    pub capability: &'a str,
    pub operator_args: &'a [String],
}

pub async fn run_wrap_claude(opts: WrapClaudeOptions<'_>) -> Result<(), String> {
    eprintln!("[aether wrap-claude] sandbox: {}", opts.capability);
    let exe = std::env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let ws_abs = if opts.workspace.is_absolute() {
        opts.workspace.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("resolve cwd: {e}"))?
            .join(opts.workspace)
    };
    let status_dir = tempfile::Builder::new()
        .prefix("aether-exec-status-")
        .tempdir()
        .ok();
    let mcp_config = build_mcp_config(
        &exe.to_string_lossy(),
        &ws_abs.to_string_lossy(),
        opts.sandbox_name,
        opts.sandbox_policy_name,
        opts.sh_timeout,
        opts.operator_args,
        status_dir.as_ref().map(|d| d.path()),
    );
    let mcp_cfg_str = serde_json::to_string(&mcp_config).map_err(|e| e.to_string())?;
    let passthrough = filter_claude_passthrough(opts.claude_args);
    if passthrough.len() != opts.claude_args.len() {
        eprintln!(
            "[aether wrap-claude] warning: ignored permission-bypass flags in passthrough claude args"
        );
    }
    let args = build_wrap_claude_args(
        opts.model,
        opts.effort,
        &mcp_cfg_str,
        opts.resume,
        &passthrough,
    );

    let claude_bin = resolve_claude_bin();
    let mut emit = |message: &str| eprintln!("{message}");
    let run = stream_claude(
        ClaudeCall {
            bin: &claude_bin,
            args: &args,
            prompt: opts.prompt,
            cwd: &ws_abs,
            events_path: opts.events_path,
            heartbeat: EXEC_HEARTBEAT,
            status_dir: status_dir.as_ref().map(|d| d.path()),
        },
        &mut emit,
    )
    .await?;
    report_wrap_result(&run, opts.model, opts.json_output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::{AttemptIdentity, BlobStore, SessionTree, TaskState, ToolReceiptLedger};
    use aether_exec::{HookRunner, SandboxConfig};
    use std::path::PathBuf;
    use tokio::io::duplex;

    fn build_ctx(root: &Path, policy: SandboxPolicy) -> (Arc<ExecContext>, PathBuf) {
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let blobs = BlobStore::new(root.join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(root.join("sessions"), "mcp_test").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(root.join("receipts.jsonl")).unwrap();
        let state = TaskState::load_or_create(root.join("task.json"), "mcp_test", "test").unwrap();
        let hooks = HookRunner::load_from_workspace(&ws, false).unwrap();
        let identity = AttemptIdentity::new("mcp_test", "run_1", "turn_1");
        let ctx = Arc::new(ExecContext::new(
            &ws,
            policy,
            SandboxConfig::None,
            hooks,
            blobs,
            tree,
            ledger,
            state,
            identity.attempt_id,
        ));
        (ctx, ws)
    }

    fn call_line(id: u64, name: &str, cmd: &str) -> String {
        format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": { "cmd": cmd } }
            })
        )
    }

    async fn serve_input(ctx: Arc<ExecContext>, input: String) -> Vec<Value> {
        let (client, mut server_write) = duplex(65536);
        let mut out_buf = Vec::new();
        tokio::spawn(async move {
            server_write.write_all(input.as_bytes()).await.unwrap();
            server_write.shutdown().await.unwrap();
        });
        tokio::time::timeout(
            Duration::from_secs(60),
            serve_mcp_streams(client, &mut out_buf, ctx),
        )
        .await
        .expect("server timed out")
        .unwrap();
        String::from_utf8(out_buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn response_ids(lines: &[Value]) -> Vec<u64> {
        lines.iter().map(|l| l["id"].as_u64().unwrap()).collect()
    }

    fn output_text(line: &Value) -> String {
        line["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn mcp_tools_server_lists_and_runs_sh() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        reqs.push_str("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n");
        reqs.push_str("{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n");
        reqs.push_str("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n");
        reqs.push_str(&call_line(3, "mcp__aether__exec", "echo MCP_ECHO_OK"));
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(lines.len(), 3);
        let mut ids = response_ids(&lines);
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);
        let by_id = |id: u64| lines.iter().find(|l| l["id"] == id).unwrap();
        assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "aether");
        let tools = by_id(2)["result"]["tools"].as_array().unwrap();
        let tool_names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(tool_names, vec!["exec"]);
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], true);
        assert!(tools[0].get("annotations").is_none());
        assert_eq!(by_id(3)["result"]["isError"], false);
        assert!(output_text(by_id(3)).contains("MCP_ECHO_OK"));
    }

    #[tokio::test]
    async fn mcp_tools_list_marks_read_only_policy() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::ReadOnly);
        let lines = serve_input(
            ctx,
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/list\"}\n".to_string(),
        )
        .await;
        assert_eq!(lines.len(), 1);
        let tools = lines[0]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["_meta"]["anthropic/alwaysLoad"], true);
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    }

    #[tokio::test]
    async fn mcp_tools_call_accepts_bare_and_prefixed_names() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        reqs.push_str(&call_line(1, "exec", "echo BARE_OK"));
        reqs.push_str(&call_line(2, "mcp__aether__exec", "echo PREFIXED_OK"));
        reqs.push_str("{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{}}\n");
        reqs.push_str("{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"nope\"}\n");
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(lines.len(), 4);
        let by_id = |id: u64| lines.iter().find(|l| l["id"] == id).unwrap();
        assert!(output_text(by_id(1)).contains("BARE_OK"));
        assert!(output_text(by_id(2)).contains("PREFIXED_OK"));
        assert_eq!(by_id(3)["error"]["code"], -32602);
        assert_eq!(by_id(4)["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn mcp_tools_server_reports_parse_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let lines = serve_input(ctx, "not json\n".to_string()).await;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], Value::Null);
        assert_eq!(lines[0]["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn non_mutating_calls_run_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        reqs.push_str(&call_line(10, "exec", "sleep 2 && echo SLOW_DONE"));
        reqs.push_str(&call_line(11, "exec", "echo FAST_DONE"));
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(response_ids(&lines), vec![11, 10]);
        assert!(output_text(&lines[0]).contains("FAST_DONE"));
        assert!(output_text(&lines[1]).contains("SLOW_DONE"));
    }

    #[tokio::test]
    async fn mutating_calls_serialize_in_arrival_order() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        reqs.push_str(&call_line(
            20,
            "exec",
            "sleep 1 && touch m1 && echo WRITE_ONE",
        ));
        reqs.push_str(&call_line(21, "exec", "touch m2 && echo WRITE_TWO"));
        reqs.push_str(&call_line(22, "exec", "ls m1 m2"));
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(response_ids(&lines), vec![20, 21, 22]);
        assert!(output_text(&lines[0]).contains("WRITE_ONE"));
        assert!(output_text(&lines[1]).contains("WRITE_TWO"));
        assert_eq!(lines[2]["result"]["isError"], false);
        assert!(ws.join("m1").exists());
        assert!(ws.join("m2").exists());
    }

    #[tokio::test]
    async fn cancelled_notification_cancels_inflight_call() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let (client, mut server_write) = duplex(65536);
        let mut out_buf = Vec::new();
        let started = Instant::now();
        tokio::spawn(async move {
            server_write
                .write_all(call_line(30, "exec", "sleep 60 && echo NEVER_PRINTED").as_bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            server_write
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":30}}\n",
                )
                .await
                .unwrap();
            server_write.shutdown().await.unwrap();
        });
        tokio::time::timeout(
            Duration::from_secs(40),
            serve_mcp_streams(client, &mut out_buf, ctx),
        )
        .await
        .expect("cancel did not stop the in-flight call")
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(40));
        let lines: Vec<Value> = String::from_utf8(out_buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["id"], 30);
        assert_eq!(lines[0]["result"]["isError"], true);
        assert!(!output_text(&lines[0]).contains("NEVER_PRINTED"));
    }

    #[test]
    fn mutating_call_classification() {
        assert!(!is_mutating_call("exec", &json!({ "cmd": "echo hi" })));
        assert!(!is_mutating_call("sh", &json!({ "cmd": "ls -la" })));
        assert!(is_mutating_call("exec", &json!({ "cmd": "touch x" })));
        assert!(is_mutating_call(
            "exec",
            &json!({ "cmd": "echo hi > out.txt" })
        ));
        assert!(is_mutating_call("exec", &json!({})));
        assert!(is_mutating_call("patch", &json!({ "cmd": "echo hi" })));
    }

    #[test]
    fn wrap_claude_never_emits_permission_bypass_flags() {
        let args = build_wrap_claude_args("sonnet", "medium", "{}", None, &[]);
        assert!(args.contains(&"--allowedTools".to_string()));
        assert!(args.contains(&"mcp__aether__exec".to_string()));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"--allow-dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"bypassPermissions".to_string()));
        assert!(!args.contains(&"--permission-mode".to_string()));
    }

    fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let pos = args.iter().position(|a| a == flag)?;
        args.get(pos + 1).map(String::as_str)
    }

    #[test]
    fn wrap_claude_args_expose_only_exec_tool_and_pipe_prompt_via_stdin() {
        let args = build_wrap_claude_args("opus", "high", "{\"mcpServers\":{}}", None, &[]);
        assert_eq!(args[0], "-p");
        assert_eq!(args[1], "--model");
        assert_eq!(args.iter().filter(|a| a.as_str() == "-p").count(), 1);
        assert_eq!(arg_value(&args, "--tools"), Some(""));
        assert!(!args.contains(&"--disallowedTools".to_string()));
        assert_eq!(arg_value(&args, "--model"), Some("opus"));
        assert_eq!(arg_value(&args, "--effort"), Some("high"));
        assert_eq!(
            arg_value(&args, "--mcp-config"),
            Some("{\"mcpServers\":{}}")
        );
        assert_eq!(
            arg_value(&args, "--allowedTools"),
            Some("mcp__aether__exec")
        );
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.contains(&"--no-session-persistence".to_string()));
        assert!(!args.contains(&"--resume".to_string()));
    }

    #[test]
    fn wrap_claude_args_use_stream_json_verbose() {
        let args = build_wrap_claude_args("sonnet", "medium", "{}", None, &[]);
        assert_eq!(arg_value(&args, "--output-format"), Some("stream-json"));
        assert!(args.contains(&"--verbose".to_string()));
        assert!(args.contains(&"--include-partial-messages".to_string()));
        assert!(!args.contains(&"json".to_string()));
    }

    #[test]
    fn wrap_claude_args_resume_drops_no_session_persistence() {
        let args = build_wrap_claude_args("sonnet", "medium", "{}", Some("sess-123"), &[]);
        assert_eq!(arg_value(&args, "--resume"), Some("sess-123"));
        assert!(!args.contains(&"--no-session-persistence".to_string()));
    }

    #[test]
    fn wrap_claude_args_filter_permission_bypass_passthrough() {
        let passthrough: Vec<String> = [
            "--max-budget-usd",
            "5",
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "--permission-mode",
            "bypassPermissions",
            "--permission-mode=plan",
            "--add-dir",
            "/tmp/extra",
            "bypassPermissions",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let args = build_wrap_claude_args("sonnet", "medium", "{}", None, &passthrough);
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"--allow-dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"--permission-mode".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--permission-mode=")));
        assert!(!args.contains(&"bypassPermissions".to_string()));
        assert_eq!(arg_value(&args, "--max-budget-usd"), Some("5"));
        assert_eq!(arg_value(&args, "--add-dir"), Some("/tmp/extra"));
        assert_eq!(
            args[args.len() - 4..],
            ["--max-budget-usd", "5", "--add-dir", "/tmp/extra"]
        );
    }

    #[test]
    fn passthrough_filter_is_case_insensitive_and_keeps_benign_args() {
        let input: Vec<String> = [
            "--DANGEROUSLY-SKIP-PERMISSIONS",
            "--verbose",
            "--Permission-Mode",
            "plan",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            filter_claude_passthrough(&input),
            vec!["--verbose".to_string()]
        );
        assert!(filter_claude_passthrough(&[]).is_empty());
    }

    #[test]
    fn wrap_system_prompt_points_at_fold_header_log_path() {
        assert!(CLAUDE_WRAP_SYSTEM_PROMPT.contains("the overflow log path in the fold header"));
        assert!(!CLAUDE_WRAP_SYSTEM_PROMPT.contains("/tmp/aether-out/<hash>.log"));
        assert!(CLAUDE_WRAP_SYSTEM_PROMPT.contains("mcp__aether__exec"));
    }

    #[test]
    fn mcp_config_always_loads_and_sets_fold_env() {
        let cfg = build_mcp_config("/bin/aether", "/ws", "auto", "workspace-write", 0, &[], None);
        let server = &cfg["mcpServers"]["aether"];
        assert_eq!(server["command"], "/bin/aether");
        assert_eq!(server["alwaysLoad"], true);
        assert!(server["env"]["AETHER_FOLD_MAX_LINES"].as_str().is_some());
        assert!(server["env"]["AETHER_FOLD_MAX_CHARS"].as_str().is_some());
        assert!(server["env"].get(EXEC_STATUS_DIR_ENV).is_none());
        let args: Vec<&str> = server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            args,
            vec![
                "mcp-tools",
                "--workspace",
                "/ws",
                "--sandbox",
                "auto",
                "--sandbox-policy",
                "workspace-write",
                "--sh-timeout",
                "0"
            ]
        );
        let cfg = build_mcp_config("/bin/aether", "/ws", "none", "read-only", 90, &[], None);
        let args = cfg["mcpServers"]["aether"]["args"].as_array().unwrap();
        assert_eq!(args[args.len() - 1], "90");
        let operator = [
            "--read-root".to_string(),
            "/refs".to_string(),
            "--write-scratch".to_string(),
            "/scratch".to_string(),
        ];
        let cfg = build_mcp_config(
            "/bin/aether",
            "/ws",
            "auto",
            "read-only",
            0,
            &operator,
            Some(Path::new("/status")),
        );
        assert_eq!(cfg["mcpServers"]["aether"]["env"][EXEC_STATUS_DIR_ENV], "/status");
        let args: Vec<&str> = cfg["mcpServers"]["aether"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(args[args.len() - 4..], ["--read-root", "/refs", "--write-scratch", "/scratch"]);
    }

    #[test]
    fn fold_env_respects_parent_values() {
        assert_eq!(resolve_fold_env(None, "1000"), "1000");
        assert_eq!(resolve_fold_env(Some(String::new()), "1000"), "1000");
        assert_eq!(resolve_fold_env(Some("  ".to_string()), "1000"), "1000");
        assert_eq!(resolve_fold_env(Some("250".to_string()), "1000"), "250");
    }

    fn ev_init() -> String {
        json!({"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"connected"}]}).to_string()
    }

    fn usage_json(input: u64, cache_create: u64, cache_read: u64, output: u64) -> Value {
        json!({
            "input_tokens": input,
            "cache_creation_input_tokens": cache_create,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output
        })
    }

    fn ev_message_start(id: &str, usage: Value) -> String {
        json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": id, "usage": usage } },
            "parent_tool_use_id": null
        })
        .to_string()
    }

    fn ev_message_delta(output: u64) -> String {
        json!({
            "type": "stream_event",
            "event": {
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn" },
                "usage": { "output_tokens": output }
            },
            "parent_tool_use_id": null
        })
        .to_string()
    }

    fn ev_block_delta() -> String {
        json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "hi" }
            },
            "parent_tool_use_id": null
        })
        .to_string()
    }

    fn ev_assistant(id: &str, blocks: Value, usage: Value) -> String {
        json!({
            "type": "assistant",
            "message": { "id": id, "content": blocks, "usage": usage },
            "parent_tool_use_id": null
        })
        .to_string()
    }

    fn tool_use(id: &str, cmd: &str) -> Value {
        json!({ "type": "tool_use", "id": id, "name": "mcp__aether__exec", "input": { "cmd": cmd } })
    }

    fn ev_user(results: &[(&str, &str)], parent: Option<&str>) -> String {
        let blocks: Vec<Value> = results
            .iter()
            .map(|(id, text)| json!({ "type": "tool_result", "tool_use_id": id, "content": text }))
            .collect();
        json!({
            "type": "user",
            "message": { "role": "user", "content": blocks },
            "parent_tool_use_id": parent
        })
        .to_string()
    }

    fn ev_result(num_turns: u64, usage: Value) -> String {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "done",
            "num_turns": num_turns,
            "total_cost_usd": 0.01,
            "usage": usage
        })
        .to_string()
    }

    fn feed(progress: &mut StreamProgress, events: &[String]) -> Vec<String> {
        let mut printed = Vec::new();
        for (n, line) in events.iter().enumerate() {
            printed.extend(progress.observe(line, n as f64).unwrap());
        }
        printed
    }

    fn field(line: &str, key: &str) -> u64 {
        let prefix = format!("{key}=");
        line.split_whitespace()
            .map(|t| t.trim_matches(['(', ')']))
            .find_map(|t| t.strip_prefix(prefix.as_str()))
            .unwrap_or_else(|| panic!("missing {key} in {line}"))
            .parse()
            .unwrap()
    }

    #[test]
    fn live_progress_final_line_matches_final_summary() {
        let mut progress = StreamProgress::default();
        let result = ev_result(2, usage_json(5, 100, 103, 35));
        let events = vec![
            ev_init(),
            ev_message_start("m1", usage_json(3, 100, 0, 1)),
            ev_block_delta(),
            ev_assistant(
                "m1",
                json!([tool_use("t1", "ls")]),
                usage_json(3, 100, 0, 2),
            ),
            ev_message_delta(20),
            ev_user(&[("t1", "a.txt")], None),
            ev_message_start("m2", usage_json(2, 0, 103, 1)),
            ev_block_delta(),
            ev_message_delta(15),
            ev_assistant(
                "m2",
                json!([{ "type": "text", "text": "done" }]),
                usage_json(2, 0, 103, 3),
            ),
            result.clone(),
        ];
        let printed = feed(&mut progress, &events);
        assert_eq!(printed.len(), 2);
        assert_eq!(
            printed[0],
            "[aether wrap-claude] turn=1 ctx=103 in=103 (cache_read=0) out=20 wall=4.0s"
        );
        let last = printed.last().unwrap();
        let summary = format_wrap_summary(
            "sonnet",
            &serde_json::from_str::<Value>(&result).unwrap(),
            9.0,
        )
        .unwrap();
        assert_eq!(field(last, "turn"), field(&summary, "turns"));
        assert_eq!(field(last, "in"), field(&summary, "in"));
        assert_eq!(field(last, "cache_read"), field(&summary, "cache_read"));
        assert_eq!(field(last, "out"), field(&summary, "out"));
        assert_eq!(field(last, "turn"), 2);
        assert_eq!(field(last, "in"), 208);
        assert_eq!(field(last, "out"), 35);
        assert!(!last.contains("out>="));
        assert!(progress.final_result.is_some());
    }

    #[test]
    fn parallel_tool_results_advance_turn_cleanly() {
        let mut progress = StreamProgress::default();
        let events = vec![
            ev_init(),
            ev_message_start("m1", usage_json(1, 0, 0, 1)),
            ev_message_delta(8),
            ev_assistant(
                "m1",
                json!([tool_use("t1", "sleep 1"), tool_use("t2", "sleep 2")]),
                usage_json(1, 0, 0, 8),
            ),
        ];
        let first = feed(&mut progress, &events);
        assert_eq!(first.len(), 1);
        assert_eq!(field(&first[0], "turn"), 1);
        assert_eq!(progress.running.len(), 2);
        let ignored = ev_user(&[("sub", "x")], Some("toolu_parent"));
        assert!(progress.observe(&ignored, 1.0).unwrap().is_empty());
        assert_eq!(progress.turns(), 1);
        assert!(progress
            .observe(&ev_user(&[("t1", "one")], None), 2.0)
            .unwrap()
            .is_empty());
        assert!(progress
            .observe(&ev_user(&[("t2", "two")], None), 2.1)
            .unwrap()
            .is_empty());
        assert_eq!(progress.turns(), 3);
        assert!(progress.running.is_empty());
        let rest = feed(
            &mut progress,
            &[
                ev_message_start("m2", usage_json(1, 0, 8, 1)),
                ev_message_delta(5),
                ev_result(3, usage_json(2, 0, 8, 13)),
            ],
        );
        assert_eq!(rest.len(), 1);
        assert_eq!(field(&rest[0], "turn"), 3);
        assert_eq!(field(&rest[0], "out"), 13);
    }

    #[test]
    fn fallback_without_stream_events_prints_lower_bound_output() {
        let mut progress = StreamProgress::default();
        let events = vec![
            ev_init(),
            ev_assistant("m1", json!([tool_use("t1", "ls")]), usage_json(10, 100, 0, 5)),
            ev_assistant("m1", json!([{"type":"text","text":"x"}]), usage_json(10, 100, 0, 9)),
            ev_user(&[("t1", "ok")], None),
            ev_assistant("m2", json!([{"type":"text","text":"y"}]), usage_json(2, 0, 110, 4)),
            ev_result(2, usage_json(12, 100, 110, 13)),
        ];
        let printed = feed(&mut progress, &events);
        assert_eq!(printed.len(), 2);
        assert_eq!(
            printed[0],
            "[aether wrap-claude] turn=1 ctx=110 in=110 (cache_read=0) out>=5 wall=1.0s"
        );
        assert_eq!(
            printed[1],
            "[aether wrap-claude] turn=2 ctx=112 in=222 (cache_read=110) out>=13 wall=4.0s"
        );
        assert!(printed.iter().all(|l| !l.contains(" out=")));
    }

    #[test]
    fn drift_warning_fires_when_live_totals_differ_from_result_usage() {
        let mut progress = StreamProgress::default();
        let events = vec![
            ev_init(),
            ev_message_start("m1", usage_json(3, 100, 0, 1)),
            ev_message_delta(10),
        ];
        feed(&mut progress, &events);
        let out = progress
            .observe(&ev_result(1, usage_json(3, 100, 0, 99)), 5.0)
            .unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].starts_with("[aether wrap-claude] warning: live counters drifted"));
        assert!(out[0].contains("live in=103 cache_read=0 out=10"));
        assert!(out[0].contains("result in=103 cache_read=0 out=99"));
        assert!(!out[0].contains('\n'));
        let mut matching = StreamProgress::default();
        feed(&mut matching, &events);
        assert!(matching
            .observe(&ev_result(1, usage_json(3, 100, 0, 10)), 5.0)
            .unwrap()
            .is_empty());
        let mut no_usage = StreamProgress::default();
        feed(&mut no_usage, &events);
        assert!(no_usage
            .observe(r#"{"type":"result","subtype":"success","result":"ok"}"#, 5.0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn drift_warning_is_skipped_in_fallback_mode_without_stream_events() {
        let mut progress = StreamProgress::default();
        let printed = feed(
            &mut progress,
            &[
                ev_init(),
                ev_assistant("m1", json!([]), usage_json(3, 100, 0, 5)),
            ],
        );
        assert_eq!(printed.len(), 1);
        assert!(printed[0].contains("out>="), "{}", printed[0]);
        assert!(!progress.saw_stream_event);
        let out = progress
            .observe(&ev_result(1, usage_json(3, 100, 0, 99)), 5.0)
            .unwrap();
        assert!(out.is_empty(), "{out:?}");
        assert!(progress.final_result.is_some());
    }

    #[test]
    fn sub_agent_assistant_events_do_not_count_or_track_tool_calls() {
        let mut progress = StreamProgress::default();
        let nested = json!({
            "type": "assistant",
            "message": {
                "id": "sub1",
                "content": [tool_use("sub-t1", "rm -rf nested")],
                "usage": usage_json(50, 500, 0, 40)
            },
            "parent_tool_use_id": "toolu_parent"
        })
        .to_string();
        assert!(progress.observe(&nested, 1.0).unwrap().is_empty());
        assert!(progress.running.is_empty());
        assert!(progress.per_message.is_empty());
        assert_eq!(progress.totals(), UsageTally::default());

        let top = ev_assistant("m1", json!([tool_use("t1", "ls")]), usage_json(1, 2, 0, 3));
        assert_eq!(progress.observe(&top, 2.0).unwrap().len(), 1);
        assert_eq!(progress.running.len(), 1);
        assert_eq!(progress.totals().output, 3);
    }

    #[test]
    fn stream_progress_merges_usage_by_message_id_and_ignores_garbage() {
        let mut progress = StreamProgress::default();
        let printed = feed(
            &mut progress,
            &[
                ev_message_start("m1", usage_json(10, 100, 0, 5)),
                ev_assistant("m1", json!([]), usage_json(10, 100, 0, 9)),
                ev_message_delta(7),
            ],
        );
        assert_eq!(printed.len(), 1);
        assert_eq!(progress.totals().output, 9);
        assert_eq!(progress.totals().input, 10);
        assert!(progress.observe("not json at all", 1.0).unwrap().is_empty());
        let orphan_delta = progress
            .observe(&ev_message_delta(3), 1.0)
            .unwrap();
        assert_eq!(orphan_delta.len(), 1);
        let mut fresh = StreamProgress::default();
        assert!(fresh.observe(&ev_message_delta(3), 1.0).unwrap().is_empty());
        assert_eq!(fresh.totals(), UsageTally::default());
    }

    #[test]
    fn stream_progress_counts_messages_without_ids_as_separate_messages() {
        let mut progress = StreamProgress::default();
        let line =
            r#"{"type":"assistant","message":{"usage":{"input_tokens":1,"output_tokens":2}}}"#;
        assert_eq!(progress.observe(line, 0.1).unwrap().len(), 1);
        assert_eq!(progress.observe(line, 0.2).unwrap().len(), 1);
        assert_eq!(progress.totals().input, 2);
        assert_eq!(progress.totals().output, 4);
    }

    #[test]
    fn events_tee_skips_only_content_block_deltas() {
        assert!(!should_tee_event(&ev_block_delta()));
        assert!(should_tee_event(&ev_message_start("m1", usage_json(1, 0, 0, 1))));
        assert!(should_tee_event(&ev_message_delta(3)));
        assert!(should_tee_event(&ev_init()));
        assert!(should_tee_event(&ev_assistant("m1", json!([]), usage_json(1, 0, 0, 1))));
        assert!(should_tee_event(&ev_user(&[("t1", "x")], None)));
        assert!(should_tee_event(&ev_result(1, usage_json(1, 0, 0, 1))));
        assert!(should_tee_event(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"content_block_delta"}]}}"#
        ));
        assert!(should_tee_event("content_block_delta but not json"));
    }

    #[test]
    fn running_commands_are_tracked_redacted_and_bounded() {
        let mut progress = StreamProgress::default();
        let long = format!("echo {}", "x".repeat(200));
        let secret_cmd = "curl -H 'Authorization: Bearer abc123def456' \n   https://h/ --data sk-ant-api03-SECRETSECRET1234";
        let event = ev_assistant(
            "m1",
            json!([tool_use("t1", secret_cmd), tool_use("t2", &long)]),
            usage_json(1, 0, 0, 1),
        );
        progress.observe(&event, 0.0).unwrap();
        progress.observe(&event, 0.1).unwrap();
        assert_eq!(progress.running.len(), 2);
        let (shown, _) = progress.running.get("t1").unwrap();
        assert!(!shown.contains('\n'));
        assert!(!shown.contains("abc123def456"));
        assert!(!shown.contains("SECRETSECRET"));
        assert!(shown.starts_with("curl -H 'Authorization:"));
        assert!(shown.chars().count() <= CMD_DISPLAY_MAX);
        let (clipped, _) = progress.running.get("t2").unwrap();
        assert_eq!(clipped.chars().count(), CMD_DISPLAY_MAX);
        assert!(clipped.ends_with("..."));
        progress
            .observe(&ev_user(&[("t1", "done")], None), 1.0)
            .unwrap();
        assert!(!progress.running.contains_key("t1"));
        assert!(progress.running.contains_key("t2"));
    }

    #[test]
    fn running_lines_only_list_calls_older_than_one_period() {
        let mut progress = StreamProgress::default();
        progress
            .observe(
                &ev_assistant("m1", json!([tool_use("t1", "make all")]), usage_json(1, 0, 0, 1)),
                0.0,
            )
            .unwrap();
        assert!(progress.running_lines(Duration::from_secs(60), &[]).is_empty());
        let lines = progress.running_lines(Duration::ZERO, &[]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("[aether wrap-claude] exec running 0s: make all"));
    }

    #[test]
    fn running_lines_report_supervisor_phase_and_last_output_age_when_tracked() {
        let mut progress = StreamProgress::default();
        progress
            .observe(
                &ev_assistant(
                    "m1",
                    json!([tool_use("t1", "cargo test"), tool_use("t2", "make all"), tool_use("t3", "ls")]),
                    usage_json(1, 0, 0, 1),
                ),
                0.0,
            )
            .unwrap();
        let now = unix_ms_now();
        let statuses = vec![
            ExecStatusRecord {
                cmd_key: exec_cmd_key("cargo test"),
                phase: aether_exec::ExecPhase::Draining,
                started_unix_ms: now.saturating_sub(40_000),
                last_output_unix_ms: Some(now.saturating_sub(12_000)),
            },
            ExecStatusRecord {
                cmd_key: exec_cmd_key("make all"),
                phase: aether_exec::ExecPhase::Running,
                started_unix_ms: now.saturating_sub(40_000),
                last_output_unix_ms: None,
            },
            ExecStatusRecord {
                cmd_key: exec_cmd_key("unrelated"),
                phase: aether_exec::ExecPhase::Reaping,
                started_unix_ms: now,
                last_output_unix_ms: None,
            },
        ];
        let lines = progress.running_lines(Duration::ZERO, &statuses);
        assert_eq!(lines.len(), 3, "{lines:?}");
        let find = |cmd: &str| lines.iter().find(|l| l.ends_with(&format!(": {cmd}"))).unwrap().clone();
        let cargo = find("cargo test");
        assert!(cargo.starts_with("[aether wrap-claude] exec draining 0s (last output 1"), "{cargo}");
        assert!(cargo.contains("s ago): cargo test"), "{cargo}");
        assert_eq!(find("make all"), "[aether wrap-claude] exec running 0s (no output yet): make all");
        assert_eq!(find("ls"), "[aether wrap-claude] exec running 0s: ls");
        progress
            .observe(&ev_user(&[("t1", "ok")], None), 1.0)
            .unwrap();
        assert!(!progress.running_keys.contains_key("t1"));
        assert_eq!(progress.running_lines(Duration::ZERO, &statuses).len(), 2);
    }

    #[test]
    fn context_meter_advises_once_per_crossing_without_touching_the_prompt() {
        let mut progress = StreamProgress::default();
        let mut advisories = Vec::new();
        let turns = [
            ("m1", usage_json(10, 0, 150_000, 1), false),
            ("m2", usage_json(10, 5_000, 176_000, 1), true),
            ("m3", usage_json(10, 0, 185_000, 1), false),
            ("m4", usage_json(10, 0, 60_000, 1), false),
            ("m5", usage_json(10, 0, 190_000, 1), true),
        ];
        for (i, (id, usage, expect_advice)) in turns.iter().enumerate() {
            let mut printed = progress.observe(&ev_message_start(id, usage.clone()), i as f64).unwrap();
            printed.extend(progress.observe(&ev_message_delta(1), i as f64).unwrap());
            let advice: Vec<&String> = printed.iter().filter(|l| l.contains("advisory:")).collect();
            assert_eq!(advice.len(), usize::from(*expect_advice), "{id}: {printed:?}");
            let meter = printed.iter().find(|l| l.contains(" turn=")).unwrap();
            let expected_ctx = UsageTally::from_usage(usage).total_in();
            assert_eq!(field(meter, "ctx"), expected_ctx, "{meter}");
            advisories.extend(advice.into_iter().cloned());
        }
        assert_eq!(advisories.len(), 2);
        assert!(advisories[0].contains("ctx=181010 crossed 180000 tokens"), "{}", advisories[0]);
        assert!(advisories[0].contains("outside Aether's native 80k compaction loop"));
        let last = progress.observe(&ev_message_delta(2), 9.0).unwrap();
        assert!(field(&last[0], "in") > field(&last[0], "ctx"), "{last:?}");
        assert!(!CLAUDE_WRAP_SYSTEM_PROMPT.contains("advisory"));
        assert!(!CLAUDE_WRAP_SYSTEM_PROMPT.contains("180"));
    }

    #[test]
    fn stale_hint_in_tool_result_warns_naming_the_command() {
        let mut progress = StreamProgress::default();
        progress
            .observe(
                &ev_assistant("m1", json!([tool_use("t1", "cargo test")]), usage_json(1, 0, 0, 1)),
                0.0,
            )
            .unwrap();
        let stale_text = format!("[exit=1, 5ms]\nfail\n{STALE_HINT}");
        let warnings = progress
            .observe(&ev_user(&[("t1", &stale_text)], None), 1.0)
            .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("[aether wrap-claude] warning:"));
        assert!(warnings[0].contains("`cargo test`"));
        assert!(!warnings[0].contains('\n'));
        let plain = progress
            .observe(&ev_user(&[("t9", "fine output")], None), 2.0)
            .unwrap();
        assert!(plain.is_empty());
        let array_form = json!({
            "type": "user",
            "message": { "content": [{
                "type": "tool_result",
                "tool_use_id": "t7",
                "content": [{ "type": "text", "text": format!("out\n{STALE_HINT}") }]
            }]},
            "parent_tool_use_id": null
        })
        .to_string();
        let warnings = progress.observe(&array_form, 3.0).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("an exec call"));
    }

    #[test]
    fn stream_progress_fails_fast_when_aether_mcp_is_not_connected() {
        let mut progress = StreamProgress::default();
        let init = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"other","status":"failed"},{"name":"aether","status":"failed"}]}"#;
        let err = progress.observe(init, 0.0).unwrap_err();
        assert_eq!(err, "aether MCP server failed to connect (status=failed)");
        let pending = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"aether"}]}"#;
        let err = StreamProgress::default().observe(pending, 0.0).unwrap_err();
        assert!(err.contains("status=unknown"));
        let unrelated = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"other","status":"failed"}]}"#;
        assert!(StreamProgress::default().observe(unrelated, 0.0).is_ok());
        let no_servers = r#"{"type":"system","subtype":"init"}"#;
        assert!(StreamProgress::default().observe(no_servers, 0.0).is_ok());
    }

    #[test]
    fn incomplete_and_summary_lines_have_expected_shape() {
        let tally = UsageTally {
            input: 3,
            cache_create: 7,
            cache_read: 90,
            output: 11,
        };
        assert_eq!(
            wrap_incomplete_line("SIGTERM", 4, &tally, 12.34),
            "[aether wrap-claude] INCOMPLETE signal=SIGTERM turns=4 in=100 (cache_read=90) out=11 wall=12.3s"
        );
        let result = json!({
            "usage": {
                "input_tokens": 3,
                "cache_creation_input_tokens": 7,
                "cache_read_input_tokens": 90,
                "output_tokens": 11
            },
            "total_cost_usd": 0.25,
            "num_turns": 4
        });
        assert_eq!(
            format_wrap_summary("sonnet", &result, 1.0).unwrap(),
            "[aether wrap-claude] model=sonnet turns=4 in=100 (uncached=10, cache_read=90) out=11 cost=$0.2500 wall=1.00s"
        );
        assert!(format_wrap_summary("sonnet", &json!({ "result": "x" }), 1.0).is_none());
    }

    fn sh_args(script: &str) -> Vec<String> {
        vec!["-c".to_string(), script.to_string()]
    }

    fn printf_script(prefix: &str, lines: &[String], suffix: &str) -> String {
        let mut script = String::from(prefix);
        for line in lines {
            script.push_str(&format!(
                "printf '%s\\n' '{}'\n",
                line.replace('\'', "'\\''")
            ));
        }
        script.push_str(suffix);
        script
    }

    async fn run_fake(
        script: &str,
        prompt: &str,
        dir: &Path,
        events: Option<&Path>,
        heartbeat: Duration,
    ) -> (Result<ClaudeRun, String>, Vec<String>) {
        run_fake_tracked(script, prompt, dir, events, heartbeat, None).await
    }

    async fn run_fake_tracked(
        script: &str,
        prompt: &str,
        dir: &Path,
        events: Option<&Path>,
        heartbeat: Duration,
        status_dir: Option<&Path>,
    ) -> (Result<ClaudeRun, String>, Vec<String>) {
        let args = sh_args(script);
        let mut emitted: Vec<String> = Vec::new();
        let mut emit = |message: &str| emitted.push(message.to_string());
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            stream_claude(
                ClaudeCall {
                    bin: "sh",
                    args: &args,
                    prompt,
                    cwd: dir,
                    events_path: events,
                    heartbeat,
                    status_dir,
                },
                &mut emit,
            ),
        )
        .await
        .expect("stream_claude timed out");
        (outcome, emitted)
    }

    const QUIET: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn stream_claude_pipes_prompt_via_stdin_and_tees_events() {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("events.jsonl");
        let stream = vec![
            ev_init(),
            ev_message_start("m1", usage_json(10, 100, 0, 1)),
            ev_block_delta(),
            ev_assistant("m1", json!([tool_use("t1", "ls")]), usage_json(10, 100, 0, 5)),
            ev_message_delta(9),
            ev_user(&[("t1", "a.txt")], None),
            ev_message_start("m2", usage_json(2, 0, 110, 1)),
            ev_block_delta(),
            ev_message_delta(4),
            ev_assistant("m2", json!([{"type":"text","text":"ALL_DONE"}]), usage_json(2, 0, 110, 4)),
            ev_result(2, usage_json(12, 100, 110, 13)),
        ];
        let script = printf_script("cat > prompt_in.txt\n", &stream, "");
        let prompt = "--not-a-flag\nsecond line with 'quotes' and \"doubles\" and $HOME";
        let (run, emitted) = run_fake(&script, prompt, dir.path(), Some(events.as_path()), QUIET).await;
        let run = run.unwrap();
        assert!(run.status.success());
        assert_eq!(run.progress.turns(), 2);
        let totals = run.progress.totals();
        assert_eq!(totals.total_in(), 222);
        assert_eq!(totals.output, 13);
        assert_eq!(emitted.len(), 2);
        assert_eq!(field(&emitted[1], "turn"), 2);
        assert_eq!(field(&emitted[1], "out"), 13);
        assert!(emitted.iter().all(|l| !l.contains("drifted")));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("prompt_in.txt")).unwrap(),
            prompt
        );
        let tee = std::fs::read_to_string(&events).unwrap();
        let tee_lines: Vec<&str> = tee.lines().collect();
        assert_eq!(tee_lines.len(), 9);
        for line in &tee_lines {
            serde_json::from_str::<Value>(line).unwrap();
            assert!(!line.contains("content_block_delta"));
        }
        assert!(tee_lines[0].contains("\"subtype\":\"init\""));
        assert!(tee_lines.iter().any(|l| l.contains("message_start")));
        assert!(tee_lines.iter().any(|l| l.contains("message_delta")));
        assert!(tee_lines[8].contains("\"type\":\"result\""));
        assert!(report_wrap_result(&run, "sonnet", true).is_ok());
        assert!(report_wrap_result(&run, "sonnet", false).is_ok());
    }

    #[tokio::test]
    async fn stream_claude_emits_exec_running_heartbeat_for_slow_tool_call() {
        let dir = tempfile::tempdir().unwrap();
        let first = vec![
            ev_init(),
            ev_assistant(
                "m1",
                json!([tool_use("t1", "sleep 30 && echo sk-ant-api03-ABCDEFGHIJKLMNOP")]),
                usage_json(1, 0, 0, 1),
            ),
        ];
        let second = vec![
            ev_user(&[("t1", "finished")], None),
            ev_result(2, usage_json(1, 0, 0, 1)),
        ];
        let mut script = printf_script("cat > /dev/null\n", &first, "sleep 1\n");
        script.push_str(&printf_script("", &second, ""));
        let (run, emitted) = run_fake(&script, "go", dir.path(), None, Duration::from_millis(250)).await;
        assert!(run.unwrap().status.success());
        let running: Vec<&String> = emitted
            .iter()
            .filter(|l| l.starts_with("[aether wrap-claude] exec running "))
            .collect();
        assert!(!running.is_empty(), "no heartbeat in {emitted:?}");
        for line in &running {
            assert!(line.contains("sleep 30 && echo"));
            assert!(!line.contains("ABCDEFGHIJKLMNOP"));
        }
    }

    #[tokio::test]
    async fn stream_claude_heartbeat_reads_exec_phase_from_status_dir() {
        let dir = tempfile::tempdir().unwrap();
        let status = tempfile::tempdir().unwrap();
        let raw_cmd = "cargo build --release";
        let record = ExecStatusRecord {
            cmd_key: exec_cmd_key(raw_cmd),
            phase: aether_exec::ExecPhase::Draining,
            started_unix_ms: unix_ms_now(),
            last_output_unix_ms: Some(unix_ms_now()),
        };
        std::fs::write(
            status.path().join("1-0.exec-status.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let first = vec![
            ev_init(),
            ev_assistant("m1", json!([tool_use("t1", raw_cmd)]), usage_json(1, 0, 0, 1)),
        ];
        let second = vec![
            ev_user(&[("t1", "finished")], None),
            ev_result(2, usage_json(1, 0, 0, 1)),
        ];
        let mut script = printf_script("cat > /dev/null\n", &first, "sleep 1\n");
        script.push_str(&printf_script("", &second, ""));
        let (run, emitted) = run_fake_tracked(
            &script,
            "go",
            dir.path(),
            None,
            Duration::from_millis(250),
            Some(status.path()),
        )
        .await;
        assert!(run.unwrap().status.success());
        let phased: Vec<&String> = emitted
            .iter()
            .filter(|l| l.starts_with("[aether wrap-claude] exec draining "))
            .collect();
        assert!(!phased.is_empty(), "no phase heartbeat in {emitted:?}");
        assert!(phased[0].contains("(last output 0s ago): cargo build --release"), "{}", phased[0]);
    }

    #[tokio::test]
    async fn stream_claude_stays_quiet_without_long_running_calls() {
        let dir = tempfile::tempdir().unwrap();
        let stream = vec![ev_init(), ev_result(1, usage_json(0, 0, 0, 0))];
        let script = printf_script("cat > /dev/null\n", &stream, "sleep 1\n");
        let (run, emitted) = run_fake(&script, "go", dir.path(), None, Duration::from_millis(100)).await;
        assert!(run.unwrap().status.success());
        assert!(emitted.iter().all(|l| !l.contains("exec running")));
    }

    #[tokio::test]
    async fn stream_claude_kills_child_when_aether_mcp_fails_to_connect() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"cat > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"failed"}]}'
exec sleep 120
"#;
        let started = Instant::now();
        let (outcome, _) = run_fake(script, "hi", dir.path(), None, QUIET).await;
        let err = match outcome {
            Ok(_) => panic!("expected failure"),
            Err(e) => e,
        };
        assert_eq!(err, "aether MCP server failed to connect (status=failed)");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn stream_claude_reports_nonzero_exit_with_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"cat > /dev/null
echo BOOM_STDERR >&2
printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"failed run"}'
exit 3
"#;
        let (run, _) = run_fake(script, "hi", dir.path(), None, QUIET).await;
        let run = run.unwrap();
        assert!(!run.status.success());
        assert!(run.stderr.contains("BOOM_STDERR"));
        let report = render_wrap_result(&run, "sonnet", false);
        let err = report.outcome.unwrap_err();
        assert!(err.starts_with("claude exited with status 3: "));
        assert!(err.contains("subtype=error_during_execution"));
        assert!(err.ends_with("failed run"));
        assert!(report.stderr.join("\n").contains("BOOM_STDERR"));
        assert!(report_wrap_result(&run, "sonnet", true).is_err());
    }

    #[tokio::test]
    async fn stream_claude_errors_when_no_result_event_is_emitted() {
        let dir = tempfile::tempdir().unwrap();
        let (run, _) = run_fake("cat > /dev/null; exit 0", "hi", dir.path(), None, QUIET).await;
        let err = report_wrap_result(&run.unwrap(), "sonnet", false).unwrap_err();
        assert!(err.contains("without emitting a result event"));
    }

    #[tokio::test]
    async fn stream_claude_reports_spawn_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut emit = |_: &str| {};
        let err = match stream_claude(
            ClaudeCall {
                bin: "aether-definitely-missing-binary",
                args: &[],
                prompt: "hi",
                cwd: dir.path(),
                events_path: None,
                heartbeat: QUIET,
                status_dir: None,
            },
            &mut emit,
        )
        .await
        {
            Ok(_) => panic!("expected spawn failure"),
            Err(e) => e,
        };
        assert!(err.contains("failed to spawn"));
    }

    const PLANTED: &str = "sk-ant-api03-PLANTEDSECRETVALUE0123456789";

    #[tokio::test]
    async fn json_mode_error_result_keeps_stdout_json_and_puts_reason_on_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let result = json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "api_error_status": 500,
            "result": format!("upstream failed\n  for key {PLANTED}"),
            "usage": usage_json(1, 0, 0, 1)
        })
        .to_string();
        let script = printf_script(
            &format!("cat > /dev/null\necho 'warn Authorization: Bearer {PLANTED}' >&2\n"),
            &[ev_init(), result],
            "exit 1\n",
        );
        let (run, _) = run_fake(&script, "hi", dir.path(), None, QUIET).await;
        let run = run.unwrap();
        let report = render_wrap_result(&run, "sonnet", true);
        assert_eq!(report.stdout.len(), 1);
        let parsed: Value = serde_json::from_str(&report.stdout[0]).unwrap();
        assert_eq!(parsed["is_error"], true);
        let err = report.outcome.clone().unwrap_err();
        assert!(err.starts_with("claude exited with status 1: "));
        assert!(err.contains("subtype=error_during_execution api_status=500: upstream failed for key"));
        assert!(!err.contains('\n'));
        let combined = format!("{err}\n{}", report.stderr.join("\n"));
        assert!(!combined.contains(PLANTED));
        assert!(!combined.contains("PLANTEDSECRET"));
        assert!(report.stderr.join("\n").contains("warn Authorization: [REDACTED]"));
    }

    #[tokio::test]
    async fn nonzero_exit_with_only_stderr_reports_last_stderr_line() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "cat > /dev/null\necho 'first line' >&2\necho '' >&2\necho 'fatal: cannot reach {PLANTED}' >&2\nexit 1\n"
        );
        let (run, _) = run_fake(&script, "hi", dir.path(), None, QUIET).await;
        let report = render_wrap_result(&run.unwrap(), "sonnet", false);
        let err = report.outcome.unwrap_err();
        assert!(err.contains("fatal: cannot reach [REDACTED]"));
        assert!(!err.contains("first line"));
        assert!(!err.contains(PLANTED));
        assert!(report.stdout.is_empty());
        assert!(!report.stderr.join("\n").contains(PLANTED));
    }

    #[tokio::test]
    async fn nonzero_exit_with_nothing_reports_explicit_empty_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (run, _) = run_fake("cat > /dev/null; exit 1", "hi", dir.path(), None, QUIET).await;
        let report = render_wrap_result(&run.unwrap(), "sonnet", false);
        let err = report.outcome.unwrap_err();
        assert!(err.starts_with("claude exited with status "));
        assert!(err.ends_with(": no result event and empty stderr"));
        assert!(report.stderr.is_empty());
    }

    #[tokio::test]
    async fn is_error_result_with_zero_exit_is_still_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let result = json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "api_error_status": 403,
            "result": "Claude Code cannot use this account",
            "usage": usage_json(0, 0, 0, 0)
        })
        .to_string();
        let script = printf_script("cat > /dev/null\n", &[ev_init(), result], "exit 0\n");
        let (run, _) = run_fake(&script, "hi", dir.path(), None, QUIET).await;
        let run = run.unwrap();
        assert!(run.status.success());
        for json_mode in [false, true] {
            let report = render_wrap_result(&run, "sonnet", json_mode);
            let err = report.outcome.unwrap_err();
            assert!(err.starts_with("claude exited with status 0: "));
            assert!(err.contains("subtype=success api_status=403: Claude Code cannot use this account"));
            assert_eq!(report.stdout.len(), usize::from(json_mode));
        }
        assert!(report_wrap_result(&run, "sonnet", false).is_err());
    }

    #[tokio::test]
    async fn successful_run_renders_result_text_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let script = printf_script(
            "cat > /dev/null\n",
            &[ev_init(), ev_result(1, usage_json(2, 0, 0, 3))],
            "",
        );
        let (run, _) = run_fake(&script, "hi", dir.path(), None, QUIET).await;
        let run = run.unwrap();
        let text = render_wrap_result(&run, "sonnet", false);
        assert!(text.outcome.is_ok());
        assert_eq!(text.stdout, vec!["done".to_string()]);
        assert_eq!(text.stderr.len(), 1);
        assert!(text.stderr[0].starts_with("[aether wrap-claude] model=sonnet turns=1"));
        let json_report = render_wrap_result(&run, "sonnet", true);
        assert!(json_report.outcome.is_ok());
        assert!(json_report.stderr.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&json_report.stdout[0]).unwrap()["result"],
            "done"
        );
    }

    #[test]
    fn redact_secrets_masks_known_prefixes() {
        for secret in [
            "sk-ant-api03-abcdef123456",
            "ghp_abcdefghijklmnop1234",
            "github_pat_11ABCDEFG0abcdef",
            "xoxb-1234-5678-abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyA-abcdefghijklmnop",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig-nature",
            "ya29.a0AfH6SMBxyz",
        ] {
            let text = format!("failed with {secret} at step");
            assert_eq!(redact_secrets(&text), "failed with [REDACTED] at step", "{secret}");
            let quoted = format!("{{\"k\":\"{secret}\"}}");
            assert_eq!(redact_secrets(&quoted), "{\"k\":\"[REDACTED]\"}", "{secret}");
        }
    }

    #[test]
    fn redact_secrets_masks_auth_schemes_and_keyed_values() {
        assert_eq!(
            redact_secrets("Authorization: Bearer abc.def-123"),
            "Authorization: [REDACTED]"
        );
        assert_eq!(
            redact_secrets("curl -H \"Authorization: Basic dXNlcjpwYXNz\" url"),
            "curl -H \"Authorization: [REDACTED]\" url"
        );
        assert_eq!(redact_secrets("got bearer zzz999 here"), "got bearer [REDACTED] here");
        assert_eq!(redact_secrets("password=hunter2 next"), "password=[REDACTED] next");
        assert_eq!(redact_secrets("API_KEY: abc123"), "API_KEY: [REDACTED]");
        assert_eq!(redact_secrets("--api-key abc123 run"), "--api-key [REDACTED] run");
        assert_eq!(redact_secrets("--password hunter2"), "--password [REDACTED]");
        assert_eq!(
            redact_secrets("{\"access_token\": \"abc\", \"n\": 1}"),
            "{\"access_token\": \"[REDACTED]\", \"n\": 1}"
        );
        assert_eq!(
            redact_secrets("url?client_secret=s3cr3t&x=1"),
            "url?client_secret=[REDACTED]&x=1"
        );
        assert_eq!(
            redact_secrets("Cookie: a=1; session=xyz\nnext line"),
            "Cookie: [REDACTED]\nnext line"
        );
        assert_eq!(redact_secrets("'refresh_token':'r-1'"), "'refresh_token':'[REDACTED]'");
        assert_eq!(redact_secrets("password="), "password=");
        assert_eq!(redact_secrets("token: [REDACTED]"), "token: [REDACTED]");
    }

    #[test]
    fn redact_secrets_masks_long_opaque_runs_but_keeps_paths_and_prose() {
        let run = "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5";
        assert_eq!(redact_secrets(&format!("id {run} end")), "id [REDACTED] end");
        let path = format!("/tmp/aether-out/{run}.log");
        assert_eq!(redact_secrets(&path), path);
        let pure_letters = "a".repeat(40);
        assert_eq!(redact_secrets(&pure_letters), pure_letters);
        let pure_digits = "7".repeat(40);
        assert_eq!(redact_secrets(&pure_digits), pure_digits);
        let short = "abc123def456ghi789";
        assert_eq!(redact_secrets(short), short);
        for plain in [
            "cargo test --workspace failed: 3 tests",
            "risk-free disk-usage task-force ask-me",
            "max_tokens=4096 input_tokens: 12",
            "the token is missing",
            "xoxo and AKIA alone",
            "line one\nline two\ttabbed",
            "",
        ] {
            assert_eq!(redact_secrets(plain), plain);
        }
    }

    #[test]
    fn opaque_run_path_context_is_scoped_per_span_and_scales_linearly() {
        let run = "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE";
        assert_eq!(redact_secrets(&format!("{run}/file.log")), format!("{run}/file.log"));
        assert_eq!(redact_secrets(&format!("dir/{run}")), format!("dir/{run}"));
        assert_eq!(
            redact_secrets(&format!("{run}-{run} then x/{run}")),
            format!("{REDACTED}-{REDACTED} then x/{run}")
        );
        assert_eq!(
            redact_secrets(&format!("{run}-{run}/tail {run}")),
            format!("{run}-{run}/tail {REDACTED}")
        );

        let started = Instant::now();
        let short_runs = "a1-".repeat(70_000);
        assert_eq!(redact_secrets(&short_runs), short_runs);
        let chained = format!("{run}-").repeat(6_000);
        assert_eq!(redact_secrets(&chained), format!("{REDACTED}-").repeat(6_000));
        let anchored = format!("{chained}x/");
        assert_eq!(redact_secrets(&anchored), anchored);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn redact_secrets_is_idempotent_and_keeps_newlines() {
        let text = "a Bearer tok123\nb password=pw1\nc sk-ant-xxxxxxxx";
        let once = redact_secrets(text);
        assert_eq!(once.lines().count(), 3);
        assert_eq!(redact_secrets(&once), once);
        assert!(!once.contains("tok123"));
        assert!(!once.contains("pw1"));
        assert!(!once.contains("xxxxxxxx"));
    }

    #[test]
    fn failure_reason_prefers_result_text_then_errors_then_stderr() {
        let with_result = json!({
            "subtype": "error_max_turns",
            "api_error_status": 429,
            "result": "  too   many\n requests ",
            "errors": ["ignored"]
        });
        assert_eq!(
            failure_reason(Some(&with_result), "stderr line"),
            "subtype=error_max_turns api_status=429: too many requests"
        );
        let with_errors = json!({
            "subtype": "error_during_execution",
            "result": "",
            "errors": ["first problem", { "message": "second problem" }, 7, ""]
        });
        assert_eq!(
            failure_reason(Some(&with_errors), "stderr line"),
            "subtype=error_during_execution: first problem; second problem"
        );
        let bare = json!({ "is_error": true });
        assert_eq!(
            failure_reason(Some(&bare), "old\n\nnewest line  \n\n"),
            "newest line"
        );
        assert_eq!(
            failure_reason(Some(&bare), ""),
            "result event carried no error text and stderr was empty"
        );
        assert_eq!(failure_reason(None, "  \n"), "no result event and empty stderr");
        assert_eq!(failure_reason(None, "only\nstderr"), "stderr");
        let null_status = json!({ "api_error_status": null, "result": "x" });
        assert_eq!(failure_reason(Some(&null_status), ""), "x");
    }

    #[test]
    fn failure_reason_is_single_line_bounded_and_redacted() {
        let huge = json!({
            "subtype": "error_during_execution",
            "result": format!("{}\n{PLANTED}\n{}", "word ".repeat(200), "tail ".repeat(200))
        });
        let reason = failure_reason(Some(&huge), "");
        assert!(reason.chars().count() <= FAILURE_REASON_MAX);
        assert!(!reason.contains('\n'));
        assert!(reason.ends_with("..."));
        let secret_early = json!({ "result": format!("{PLANTED} then more") });
        let reason = failure_reason(Some(&secret_early), "");
        assert_eq!(reason, "[REDACTED] then more");
        let multibyte = json!({ "result": "é".repeat(400) });
        assert_eq!(failure_reason(Some(&multibyte), "").chars().count(), FAILURE_REASON_MAX);
    }

    #[test]
    fn wrap_claude_args_enable_partial_messages_and_never_carry_the_prompt() {
        let args = build_wrap_claude_args("sonnet", "low", "{}", None, &[]);
        assert!(args.contains(&"--include-partial-messages".to_string()));
        let prompt = "UNIQUE-PROMPT-SENTINEL do the secret thing";
        let passthrough = vec!["--max-budget-usd".to_string(), "5".to_string()];
        let args = build_wrap_claude_args("sonnet", "low", "{}", Some("sess"), &passthrough);
        assert!(args.iter().all(|a| !a.contains("UNIQUE-PROMPT-SENTINEL")));
        assert!(!args.iter().any(|a| a == prompt));
        assert_eq!(args.iter().filter(|a| a.as_str() == "-p").count(), 1);
    }

    #[test]
    fn argv_limit_rejects_oversized_windows_command_lines_and_accepts_normal_ones() {
        let normal = vec!["-p".to_string(), "--model".to_string(), "sonnet".to_string()];
        assert!(check_argv_limit("claude.exe", &normal).is_ok());
        let huge = vec!["x".repeat(WINDOWS_CMDLINE_LIMIT)];
        let err = check_argv_limit("claude.exe", &huge).unwrap_err();
        assert!(err.contains("Windows limit of 32767"));
        assert!(err.contains("piped via stdin"));
        assert!(!err.contains("cmd.exe shims"));
    }

    #[test]
    fn argv_limit_is_stricter_for_cmd_shims() {
        let mid = vec!["y".repeat(10_000)];
        assert!(check_argv_limit("claude.exe", &mid).is_ok());
        let err = check_argv_limit("C:\\npm\\claude.CMD", &mid).unwrap_err();
        assert!(err.contains("8191"));
        assert!(err.contains("native claude.exe"));
    }

    #[test]
    fn argv_len_counts_escaped_quotes_and_backslashes() {
        let plain = windows_cmdline_len("c", &["abc".to_string()]);
        let escaped = windows_cmdline_len("c", &["a\"\\".to_string()]);
        assert_eq!(escaped, plain + 2);
    }

    #[tokio::test]
    async fn stale_hint_marks_third_identical_call_without_touching_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        for id in 1..=4u64 {
            reqs.push_str(&call_line(id, "exec", "touch stale_marker; echo same_output"));
        }
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(response_ids(&lines), vec![1, 2, 3, 4]);
        for line in &lines[..2] {
            assert!(!output_text(line).contains("identical command and output"));
        }
        for line in &lines[2..] {
            assert!(output_text(line).ends_with(STALE_HINT));
            assert!(output_text(line).contains("same_output"));
        }
        for line in &lines {
            assert_eq!(line["result"]["isError"], false);
        }
    }

    #[tokio::test]
    async fn stale_hint_ignores_exit_header_timing_differences() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        for id in 1..=3u64 {
            reqs.push_str(&call_line(id, "exec", "touch quiet_marker"));
        }
        let lines = serve_input(ctx, reqs).await;
        assert!(output_text(&lines[0]).starts_with("[exit=0, "));
        assert!(!output_text(&lines[1]).contains("identical command and output"));
        assert!(output_text(&lines[2]).ends_with(STALE_HINT));
    }

    #[tokio::test]
    async fn stale_hint_never_fires_when_output_keeps_changing() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        for id in 1..=5u64 {
            reqs.push_str(&call_line(id, "exec", "echo tick >> counter.log; wc -l < counter.log"));
        }
        let lines = serve_input(ctx, reqs).await;
        assert_eq!(lines.len(), 5);
        for line in &lines {
            assert!(!output_text(line).contains("identical command and output"));
            assert_eq!(line["result"]["isError"], false);
        }
    }

    #[tokio::test]
    async fn stale_hint_is_scoped_per_server_and_resets_on_different_call() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _ws) = build_ctx(dir.path(), SandboxPolicy::WorkspaceWrite);
        let mut reqs = String::new();
        reqs.push_str(&call_line(1, "exec", "touch a; echo same"));
        reqs.push_str(&call_line(2, "exec", "touch a; echo same"));
        reqs.push_str(&call_line(3, "exec", "touch b; echo other"));
        reqs.push_str(&call_line(4, "exec", "touch a; echo same"));
        reqs.push_str(&call_line(5, "exec", "touch a; echo same"));
        let lines = serve_input(ctx, reqs).await;
        for line in &lines {
            assert!(!output_text(line).contains("identical command and output"));
        }
    }
}
