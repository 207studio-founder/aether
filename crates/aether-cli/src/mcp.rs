use aether_core::{builtin_tools, ToolCall};
use aether_exec::{ExecContext, ToolExecutor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;

pub const CLAUDE_WRAP_SYSTEM_PROMPT: &str = "\
You are Aether, an autonomous software and systems engineer. Act directly with minimal preamble.

Tool:
- mcp__aether__exec(cmd, cwd?, timeout_s?): Run workspace shell commands and pipelines. `apply_patch` is pre-installed on PATH for atomic Codex (`*** Begin Patch`) or unified diffs via stdin. Large raw outputs write to `/tmp/aether-out/<hash>.log` with folded previews; inspect them directly with `mcp__aether__exec`.

Rules:
- Use only `mcp__aether__exec`. Batch independent read-only calls in parallel when helpful.
- Verify deliverables, required outputs, and tests before finishing.
- Do not delete build caches such as `.bench-target` after passing tests.
- Keep final responses concise.";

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
    let executor = ToolExecutor::new(exec_ctx);
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: McpRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = McpResponse::err(Value::Null, -32700, format!("parse error: {e}"));
                write_json_line(&mut writer, &resp).await?;
                continue;
            }
        };
        let Some(id) = req.id else {
            continue;
        };
        let resp = dispatch_mcp_request(id, &req.method, req.params, &executor).await;
        write_json_line(&mut writer, &resp).await?;
    }
    Ok(())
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

async fn dispatch_mcp_request(
    id: Value,
    method: &str,
    params: Value,
    executor: &ToolExecutor,
) -> McpResponse {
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
            let tools: Vec<Value> = builtin_tools()
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.parameters
                    })
                })
                .collect();
            McpResponse::ok(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let raw_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let tool_name = raw_name.strip_prefix("mcp__aether__").unwrap_or(raw_name);
            if tool_name.is_empty() {
                return McpResponse::err(id, -32602, "missing params.name");
            }
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let call = ToolCall {
                id: format!("mcp_{}", id),
                name: tool_name.to_string(),
                arguments,
            };
            let res = executor.execute_one(call).await;
            McpResponse::ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": res.output }],
                    "isError": res.is_error
                }),
            )
        }
        _ => McpResponse::err(id, -32601, format!("method not found: {method}")),
    }
}

pub fn build_wrap_claude_args(
    prompt: &str,
    model: &str,
    effort: &str,
    mcp_cfg_str: &str,
) -> Vec<String> {
    vec![
        "-p".to_string(),
        prompt.to_string(),
        "--model".to_string(),
        model.to_string(),
        "--effort".to_string(),
        effort.to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--strict-mcp-config".to_string(),
        "--disable-slash-commands".to_string(),
        "--no-chrome".to_string(),
        "--no-session-persistence".to_string(),
        "--disallowedTools".to_string(),
        "Bash,Read,Edit,Write,Glob,Grep,WebFetch,WebSearch,NotebookEdit,Agent,Task,TodoWrite,Skill".to_string(),
        "--mcp-config".to_string(),
        mcp_cfg_str.to_string(),
        "--allowedTools".to_string(),
        "mcp__aether__exec".to_string(),
        "--system-prompt".to_string(),
        CLAUDE_WRAP_SYSTEM_PROMPT.to_string(),
        "--output-format".to_string(),
        "json".to_string(),
    ]
}

pub async fn run_wrap_claude(
    prompt: &str,
    model: &str,
    effort: &str,
    workspace: &Path,
    sandbox_name: &str,
    sandbox_policy_name: &str,
    json_output: bool,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let ws_abs = if workspace.is_absolute() {
        workspace.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("resolve cwd: {e}"))?
            .join(workspace)
    };
    let ws_str = ws_abs.to_string_lossy().to_string();
    let mcp_config = json!({
        "mcpServers": {
            "aether": {
                "command": exe.to_string_lossy(),
                "args": [
                    "mcp-tools",
                    "--workspace",
                    ws_str,
                    "--sandbox",
                    sandbox_name,
                    "--sandbox-policy",
                    sandbox_policy_name
                ]
            }
        }
    });
    let mcp_cfg_str = serde_json::to_string(&mcp_config).map_err(|e| e.to_string())?;
    let args = build_wrap_claude_args(prompt, model, effort, &mcp_cfg_str);

    let t0 = std::time::Instant::now();
    let out = Command::new("claude")
        .current_dir(&ws_abs)
        .args(&args)
        .output()
        .await
        .map_err(|e| format!("failed to spawn `claude`: {e}"))?;

    let wall_s = t0.elapsed().as_secs_f64();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    if json_output {
        if !stdout.is_empty() {
            print!("{stdout}");
        }
        if !out.status.success() {
            if !stderr.is_empty() {
                eprint!("{stderr}");
            }
            return Err(format!("claude exited with status {}", out.status));
        }
        return Ok(());
    }

    if !out.status.success() {
        return Err(format!(
            "claude exited with status {}: {} {}",
            out.status,
            stderr.trim(),
            stdout.trim()
        ));
    }

    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "result": stdout }));
    let result_text = parsed
        .get("result")
        .and_then(|v| v.as_str())
        .unwrap_or(stdout.trim());
    println!("{result_text}");

    if let Some(usage) = parsed.get("usage") {
        let inp = usage.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
        let cache_create = usage
            .get("cache_creation_input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let out_tok = usage
            .get("output_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cost = parsed
            .get("total_cost_usd")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let turns = parsed.get("num_turns").and_then(|v| v.as_u64()).unwrap_or(1);
        let total_in = inp + cache_create + cache_read;
        eprintln!(
            "[aether wrap-claude] model={model} turns={turns} in={total_in} (uncached={}, cache_read={cache_read}) out={out_tok} cost=${cost:.4} wall={wall_s:.2}s",
            inp + cache_create
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::{AttemptIdentity, BlobStore, SessionTree, TaskState, ToolReceiptLedger};
    use aether_exec::{HookRunner, SandboxConfig, SandboxPolicy};
    use tokio::io::duplex;

    #[tokio::test]
    async fn mcp_tools_server_lists_and_runs_sh() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(dir.path().join("sessions"), "mcp_test").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(dir.path().join("receipts.jsonl")).unwrap();
        let state = TaskState::load_or_create(dir.path().join("task.json"), "mcp_test", "test").unwrap();
        let hooks = HookRunner::load_from_workspace(&ws, false).unwrap();
        let identity = AttemptIdentity::new("mcp_test", "run_1", "turn_1");
        let ctx = Arc::new(ExecContext::new(
            &ws,
            SandboxPolicy::WorkspaceWrite,
            SandboxConfig::None,
            hooks,
            blobs,
            tree,
            ledger,
            state,
            identity.attempt_id,
        ));

        let reqs = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"sh\",\"arguments\":{\"cmd\":\"echo MCP_ECHO_OK\"}}}\n"
        );
        let (client, mut server_write) = duplex(16384);
        let mut out_buf = Vec::new();
        tokio::spawn(async move {
            server_write.write_all(reqs.as_bytes()).await.unwrap();
            server_write.shutdown().await.unwrap();
        });
        serve_mcp_streams(client, &mut out_buf, ctx).await.unwrap();
        let out_str = String::from_utf8(out_buf).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "aether");
        let tool_names: Vec<&str> = lines[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(tool_names, vec!["exec"]);
        assert_eq!(lines[2]["id"], 3);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert!(lines[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("MCP_ECHO_OK"));
    }

    #[test]
    fn wrap_claude_never_emits_permission_bypass_flags() {
        let args = build_wrap_claude_args("hi", "sonnet", "medium", "{}");
        assert!(args.contains(&"--allowedTools".to_string()));
        assert!(args.contains(&"mcp__aether__exec".to_string()));
        assert!(!args.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(!args.contains(&"bypassPermissions".to_string()));
        assert!(!args.contains(&"--permission-mode".to_string()));
    }
}
