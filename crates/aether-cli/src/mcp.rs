use aether_core::{builtin_tools, ToolCall};
use aether_exec::{is_mutating_shell_cmd, ExecContext, SandboxPolicy, ToolExecutor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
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

async fn run_tool_call_job(
    job: ToolCallJob,
    executor: Arc<ToolExecutor>,
    exec_lock: Arc<RwLock<()>>,
    inflight: Arc<Mutex<InflightMap>>,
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
            let res = executor
                .execute_one_with_cancel(call, Some(cancel_rx))
                .await;
            let payload = json!({
                "content": [{ "type": "text", "text": res.output }],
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
) -> Value {
    json!({
        "mcpServers": {
            "aether": {
                "command": exe,
                "args": [
                    "mcp-tools",
                    "--workspace",
                    workspace,
                    "--sandbox",
                    sandbox_name,
                    "--sandbox-policy",
                    sandbox_policy_name,
                    "--sh-timeout",
                    sh_timeout.to_string()
                ],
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
    })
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
}

#[derive(Debug, Default)]
struct StreamProgress {
    turns: u64,
    per_message: HashMap<String, UsageTally>,
    anonymous: UsageTally,
    final_result: Option<Value>,
}

impl StreamProgress {
    fn totals(&self) -> UsageTally {
        let mut sum = self.anonymous;
        for tally in self.per_message.values() {
            sum.add(tally);
        }
        sum
    }

    fn observe(&mut self, line: &str, wall_s: f64) -> Result<Option<String>, String> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return Ok(None);
        };
        let kind = event
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        match kind.as_deref() {
            Some("system") => {
                if event.get("subtype").and_then(|v| v.as_str()) == Some("init") {
                    check_mcp_init(&event)?;
                }
                Ok(None)
            }
            Some("assistant") => {
                let message = event.get("message");
                let tally = message
                    .and_then(|m| m.get("usage"))
                    .map(UsageTally::from_usage)
                    .unwrap_or_default();
                let message_id = message.and_then(|m| m.get("id")).and_then(|v| v.as_str());
                let is_new_turn = match message_id {
                    Some(mid) => match self.per_message.entry(mid.to_string()) {
                        Entry::Vacant(slot) => {
                            slot.insert(tally);
                            true
                        }
                        Entry::Occupied(mut slot) => {
                            slot.get_mut().merge_max(&tally);
                            false
                        }
                    },
                    None => {
                        self.anonymous.add(&tally);
                        true
                    }
                };
                if !is_new_turn {
                    return Ok(None);
                }
                self.turns += 1;
                Ok(Some(wrap_progress_line(self.turns, &self.totals(), wall_s)))
            }
            Some("result") => {
                self.final_result = Some(event);
                Ok(None)
            }
            _ => Ok(None),
        }
    }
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

fn wrap_progress_line(turn: u64, tally: &UsageTally, wall_s: f64) -> String {
    format!(
        "[aether wrap-claude] turn={turn} in={} (cache_read={}) out={} wall={wall_s:.1}s",
        tally.total_in(),
        tally.cache_read,
        tally.output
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
            progress.turns,
            &progress.totals(),
            t0.elapsed().as_secs_f64()
        )
    );
    let _ = child.kill().await;
    format!("interrupted by {signal} before claude finished")
}

async fn stream_claude(
    bin: &str,
    args: &[String],
    prompt: &str,
    cwd: &Path,
    events_path: Option<&Path>,
) -> Result<ClaudeRun, String> {
    let mut events = match events_path {
        Some(path) => Some(open_events_file(path).await?),
        None => None,
    };
    let mut signals = TermSignals::new()?;
    let t0 = Instant::now();
    let mut child = Command::new(bin)
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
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
    loop {
        tokio::select! {
            next = line_rx.recv() => {
                let Some(line) = next else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                tee_event(&mut events, &line).await;
                match progress.observe(&line, t0.elapsed().as_secs_f64()) {
                    Ok(Some(msg)) => eprintln!("{msg}"),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill().await;
                        stdin_task.abort();
                        reader_task.abort();
                        return Err(e);
                    }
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

fn report_wrap_result(run: &ClaudeRun, model: &str, json_output: bool) -> Result<(), String> {
    let result = run.progress.final_result.as_ref();
    if json_output {
        if let Some(r) = result {
            println!("{}", serde_json::to_string(r).map_err(|e| e.to_string())?);
        }
        if !run.status.success() {
            if !run.stderr.is_empty() {
                eprint!("{}", run.stderr);
            }
            return Err(format!("claude exited with status {}", run.status));
        }
        if result.is_none() {
            return Err("claude exited without emitting a result event".to_string());
        }
        return Ok(());
    }

    let result_text = result
        .and_then(|r| r.get("result"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !run.status.success() {
        return Err(format!(
            "claude exited with status {}: {} {}",
            run.status,
            run.stderr.trim(),
            result_text.trim()
        ));
    }
    let Some(result) = result else {
        return Err("claude exited without emitting a result event".to_string());
    };
    println!("{result_text}");
    if let Some(summary) = format_wrap_summary(model, result, run.wall_s) {
        eprintln!("{summary}");
    }
    Ok(())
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
}

pub async fn run_wrap_claude(opts: WrapClaudeOptions<'_>) -> Result<(), String> {
    if opts.sandbox_name == "none" && opts.sandbox_policy_name == "read-only" {
        eprintln!(
            "[aether wrap-claude] warning: --sandbox none with --sandbox-policy read-only enforces read-only only through best-effort shell command filtering, not OS-level isolation"
        );
    }
    let exe = std::env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let ws_abs = if opts.workspace.is_absolute() {
        opts.workspace.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("resolve cwd: {e}"))?
            .join(opts.workspace)
    };
    let mcp_config = build_mcp_config(
        &exe.to_string_lossy(),
        &ws_abs.to_string_lossy(),
        opts.sandbox_name,
        opts.sandbox_policy_name,
        opts.sh_timeout,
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

    let run = stream_claude("claude", &args, opts.prompt, &ws_abs, opts.events_path).await?;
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
        let cfg = build_mcp_config("/bin/aether", "/ws", "auto", "workspace-write", 0);
        let server = &cfg["mcpServers"]["aether"];
        assert_eq!(server["command"], "/bin/aether");
        assert_eq!(server["alwaysLoad"], true);
        assert!(server["env"]["AETHER_FOLD_MAX_LINES"].as_str().is_some());
        assert!(server["env"]["AETHER_FOLD_MAX_CHARS"].as_str().is_some());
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
        let cfg = build_mcp_config("/bin/aether", "/ws", "none", "read-only", 90);
        let args = cfg["mcpServers"]["aether"]["args"].as_array().unwrap();
        assert_eq!(args[args.len() - 1], "90");
    }

    #[test]
    fn fold_env_respects_parent_values() {
        assert_eq!(resolve_fold_env(None, "1000"), "1000");
        assert_eq!(resolve_fold_env(Some(String::new()), "1000"), "1000");
        assert_eq!(resolve_fold_env(Some("  ".to_string()), "1000"), "1000");
        assert_eq!(resolve_fold_env(Some("250".to_string()), "1000"), "250");
    }

    #[test]
    fn stream_progress_tracks_turns_and_dedupes_message_ids() {
        let mut progress = StreamProgress::default();
        let init = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"connected"}]}"#;
        assert_eq!(progress.observe(init, 0.0).unwrap(), None);
        let first = r#"{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":5}}}"#;
        let msg = progress.observe(first, 1.26).unwrap().unwrap();
        assert_eq!(
            msg,
            "[aether wrap-claude] turn=1 in=110 (cache_read=0) out=5 wall=1.3s"
        );
        let same_message = r#"{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":9}}}"#;
        assert_eq!(progress.observe(same_message, 1.5).unwrap(), None);
        let second = r#"{"type":"assistant","message":{"id":"m2","usage":{"input_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":110,"output_tokens":4}}}"#;
        let msg = progress.observe(second, 2.0).unwrap().unwrap();
        assert_eq!(
            msg,
            "[aether wrap-claude] turn=2 in=222 (cache_read=110) out=13 wall=2.0s"
        );
        assert_eq!(progress.turns, 2);
        let totals = progress.totals();
        assert_eq!(totals.input, 12);
        assert_eq!(totals.cache_create, 100);
        assert_eq!(totals.cache_read, 110);
        assert_eq!(totals.output, 13);
        assert!(progress.final_result.is_none());
        let result = r#"{"type":"result","subtype":"success","result":"ok"}"#;
        assert_eq!(progress.observe(result, 3.0).unwrap(), None);
        assert_eq!(progress.final_result.as_ref().unwrap()["result"], "ok");
        assert_eq!(progress.observe("not json at all", 3.0).unwrap(), None);
    }

    #[test]
    fn stream_progress_counts_messages_without_ids_as_separate_turns() {
        let mut progress = StreamProgress::default();
        let line =
            r#"{"type":"assistant","message":{"usage":{"input_tokens":1,"output_tokens":2}}}"#;
        assert!(progress.observe(line, 0.1).unwrap().is_some());
        assert!(progress.observe(line, 0.2).unwrap().is_some());
        assert_eq!(progress.turns, 2);
        assert_eq!(progress.totals().input, 2);
        assert_eq!(progress.totals().output, 4);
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

    #[tokio::test]
    async fn stream_claude_pipes_prompt_via_stdin_and_tees_events() {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("events.jsonl");
        let script = r#"cat > prompt_in.txt
printf '%s\n' '{"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"connected"}]}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":5}}}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":0,"output_tokens":9}}}'
printf '%s\n' '{"type":"assistant","message":{"id":"m2","usage":{"input_tokens":2,"cache_creation_input_tokens":0,"cache_read_input_tokens":110,"output_tokens":4}}}'
printf '%s\n' '{"type":"result","subtype":"success","result":"ALL_DONE","num_turns":2,"total_cost_usd":0.5,"usage":{"input_tokens":12,"cache_creation_input_tokens":100,"cache_read_input_tokens":110,"output_tokens":13}}'
"#;
        let prompt = "--not-a-flag\nsecond line with 'quotes' and \"doubles\" and $HOME";
        let run = tokio::time::timeout(
            Duration::from_secs(30),
            stream_claude(
                "sh",
                &sh_args(script),
                prompt,
                dir.path(),
                Some(events.as_path()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(run.status.success());
        assert_eq!(run.progress.turns, 2);
        let totals = run.progress.totals();
        assert_eq!(totals.total_in(), 222);
        assert_eq!(totals.output, 13);
        assert_eq!(
            run.progress.final_result.as_ref().unwrap()["result"],
            "ALL_DONE"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("prompt_in.txt")).unwrap(),
            prompt
        );
        let tee = std::fs::read_to_string(&events).unwrap();
        let tee_lines: Vec<&str> = tee.lines().collect();
        assert_eq!(tee_lines.len(), 5);
        for line in &tee_lines {
            serde_json::from_str::<Value>(line).unwrap();
        }
        assert!(tee_lines[0].contains("\"subtype\":\"init\""));
        assert!(tee_lines[4].contains("\"type\":\"result\""));
        assert!(report_wrap_result(&run, "sonnet", true).is_ok());
        assert!(report_wrap_result(&run, "sonnet", false).is_ok());
    }

    #[tokio::test]
    async fn stream_claude_kills_child_when_aether_mcp_fails_to_connect() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"cat > /dev/null
printf '%s\n' '{"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"failed"}]}'
exec sleep 120
"#;
        let started = Instant::now();
        let err = match tokio::time::timeout(
            Duration::from_secs(30),
            stream_claude("sh", &sh_args(script), "hi", dir.path(), None),
        )
        .await
        .unwrap()
        {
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
        let run = stream_claude("sh", &sh_args(script), "hi", dir.path(), None)
            .await
            .unwrap();
        assert!(!run.status.success());
        assert!(run.stderr.contains("BOOM_STDERR"));
        let err = report_wrap_result(&run, "sonnet", false).unwrap_err();
        assert!(err.contains("BOOM_STDERR"));
        assert!(err.contains("failed run"));
        assert!(report_wrap_result(&run, "sonnet", true).is_err());
    }

    #[tokio::test]
    async fn stream_claude_errors_when_no_result_event_is_emitted() {
        let dir = tempfile::tempdir().unwrap();
        let run = stream_claude(
            "sh",
            &sh_args("cat > /dev/null; exit 0"),
            "hi",
            dir.path(),
            None,
        )
        .await
        .unwrap();
        let err = report_wrap_result(&run, "sonnet", false).unwrap_err();
        assert!(err.contains("without emitting a result event"));
    }

    #[tokio::test]
    async fn stream_claude_reports_spawn_failure() {
        let dir = tempfile::tempdir().unwrap();
        let err = match stream_claude(
            "aether-definitely-missing-binary",
            &[],
            "hi",
            dir.path(),
            None,
        )
        .await
        {
            Ok(_) => panic!("expected spawn failure"),
            Err(e) => e,
        };
        assert!(err.contains("failed to spawn"));
    }
}
