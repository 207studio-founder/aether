use crate::agent::{AgentConfig, AgentEvent, AgentLoop};
use crate::config::AppPaths;
use aether_auth::AccountPool;
use aether_core::{
    turn_zero_overhead_tokens, validate_session_id, AttemptIdentity, BlobStore, SessionTree,
    TaskState, ToolReceiptLedger, SYSTEM_PROMPT,
};
use aether_exec::{builtin_manifests, ExecContext, HookRunner, SandboxConfig, SandboxPolicy};
use aether_wire::WireClient;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const MAX_RPC_LINE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct RpcRequest {
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcErrorObj>,
}

#[derive(Debug, Serialize)]
struct RpcErrorObj {
    code: i32,
    message: String,
}

#[derive(Debug, Serialize)]
struct RpcNotification {
    jsonrpc: &'static str,
    method: &'static str,
    params: Value,
}

pub async fn run_rpc_stdio(
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    default_workspace: PathBuf,
    sandbox: SandboxConfig,
    trust_hooks: bool,
) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_streams(
        stdin,
        stdout,
        paths,
        pool,
        wire,
        default_workspace,
        sandbox,
        trust_hooks,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_streams<R, W>(
    reader: R,
    mut writer: W,
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    default_workspace: PathBuf,
    sandbox: SandboxConfig,
    trust_hooks: bool,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut sessions: HashMap<String, AgentLoop> = HashMap::new();

    loop {
        let mut line_bytes = Vec::new();
        let read_res = read_bounded_line(&mut reader, &mut line_bytes, MAX_RPC_LINE_BYTES).await;
        match read_res {
            Ok(0) => break,
            Ok(_) => {}
            Err(LineReadError::TooLong) => {
                write_json_line(
                    &mut writer,
                    &err_resp(Value::Null, -32600, "request line exceeded 2MB limit".into()),
                )
                .await?;
                continue;
            }
            Err(LineReadError::Io(e)) => return Err(e.to_string()),
        }

        let line = match std::str::from_utf8(&line_bytes) {
            Ok(s) => s.trim(),
            Err(_) => {
                write_json_line(
                    &mut writer,
                    &err_resp(Value::Null, -32700, "invalid UTF-8 in JSON-RPC request".into()),
                )
                .await?;
                continue;
            }
        };
        if line.is_empty() {
            continue;
        }

        let req: RpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                write_json_line(
                    &mut writer,
                    &err_resp(Value::Null, -32700, format!("parse error: {e}")),
                )
                .await?;
                continue;
            }
        };

        if let Some(ver) = req.jsonrpc.as_deref() {
            if ver != "2.0" {
                if let Some(id) = req.id {
                    write_json_line(
                        &mut writer,
                        &err_resp(id, -32600, format!("unsupported jsonrpc version: {ver}")),
                    )
                    .await?;
                }
                continue;
            }
        }

        let is_notification = req.id.is_none();
        let id = req.id.unwrap_or(Value::Null);
        let mut should_exit = false;

        let resp = match req.method.as_str() {
            "initialize" => RpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "name": "aether",
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocol": "ndjson-rpc-2.0",
                    "capabilities": {
                        "streaming": true,
                        "dag_sessions": true,
                        "task_state_handoff": true,
                        "idempotent_receipts": true,
                        "transports": ["direct_http", "json_rpc", "stream_json", "acp", "pty"]
                    }
                })),
                error: None,
            },
            "prompt/inspect" => {
                let (pt, tt, total) = turn_zero_overhead_tokens();
                RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "prompt_tokens": pt,
                        "tool_tokens": tt,
                        "total_turn0_tokens": total,
                        "system_prompt": SYSTEM_PROMPT
                    })),
                    error: None,
                }
            }
            "driver/list" => {
                let manifests = builtin_manifests();
                RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(serde_json::to_value(manifests).unwrap_or(Value::Null)),
                    error: None,
                }
            }
            "auth/status" => {
                let list: Vec<Value> = pool
                    .list_status()
                    .into_iter()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "provider": s.provider,
                            "label": s.label,
                            "method": s.method,
                            "cooldown_remaining_s": s.cooldown_remaining_s,
                            "expires_in_s": s.expires_in_s,
                        })
                    })
                    .collect();
                RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(Value::Array(list)),
                    error: None,
                }
            }
            "session/create" => {
                let sid = req
                    .params
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("s-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                if let Err(e) = validate_session_id(&sid) {
                    err_resp(id, -32602, e.to_string())
                } else {
                    let ws = req
                        .params
                        .get("workspace")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or_else(|| default_workspace.clone());
                    let goal = req
                        .params
                        .get("goal")
                        .and_then(Value::as_str)
                        .unwrap_or("rpc session")
                        .to_string();
                    match build_agent_loop(&paths, &wire, &sid, ws, goal, sandbox, trust_hooks) {
                        Ok(agent) => {
                            sessions.insert(sid.clone(), agent);
                            RpcResponse {
                                jsonrpc: "2.0",
                                id,
                                result: Some(json!({ "session_id": sid })),
                                error: None,
                            }
                        }
                        Err(e) => err_resp(id, -32000, e),
                    }
                }
            }
            "session/tree" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else if let Some(agent) = sessions.get(sid) {
                    let rendered = agent.executor().context().tree.lock().unwrap().render_tree();
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({ "tree": rendered })),
                        error: None,
                    }
                } else {
                    err_resp(id, -32602, format!("unknown session: {sid}"))
                }
            }
            "session/rewind" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                let target = req.params.get("target").and_then(Value::as_str).unwrap_or("");
                let note = req.params.get("note").and_then(Value::as_str).unwrap_or("rpc rewind");
                if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else if let Some(agent) = sessions.get(sid) {
                    let mut tree = agent.executor().context().tree.lock().unwrap();
                    match tree.rewind(target, note) {
                        Ok(new_head) => RpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: Some(json!({ "new_head": new_head })),
                            error: None,
                        },
                        Err(e) => err_resp(id, -32001, e.to_string()),
                    }
                } else {
                    err_resp(id, -32602, format!("unknown session: {sid}"))
                }
            }
            "task/state" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else if let Some(agent) = sessions.get(sid) {
                    let st = agent.executor().context().task_state.lock().unwrap().clone();
                    let capsule = st.render_handoff_capsule(2000);
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({ "state": st, "handoff_capsule": capsule })),
                        error: None,
                    }
                } else {
                    err_resp(id, -32602, format!("unknown session: {sid}"))
                }
            }
            "turn/run" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else {
                    let prompt = req.params.get("prompt").and_then(Value::as_str).unwrap_or("");
                    let provider = req.params.get("provider").and_then(Value::as_str).unwrap_or("openai");
                    let model = req
                        .params
                        .get("model")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| pool.spec(provider).map(|s| s.default_model.clone()))
                        .unwrap_or_else(|| "gpt-5.2-codex".into());

                    if !sessions.contains_key(sid) {
                        let agent = build_agent_loop(
                            &paths,
                            &wire,
                            sid,
                            default_workspace.clone(),
                            prompt.to_string(),
                            sandbox,
                            trust_hooks,
                        );
                        match agent {
                            Ok(a) => {
                                sessions.insert(sid.to_string(), a);
                            }
                            Err(e) => {
                                if !is_notification {
                                    write_json_line(&mut writer, &err_resp(id, -32000, e)).await?;
                                }
                                continue;
                            }
                        }
                    }

                    let agent = sessions.get_mut(sid).unwrap();
                    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);
                    let cfg = AgentConfig {
                        provider: provider.to_string(),
                        model,
                        max_turns: 24,
                        max_tokens: 4096,
                        reasoning_effort: None,
                        service_tier: None,
                    };

                    let turn_res = {
                        let run_fut = agent.run_turn(&cfg, prompt, Some(ev_tx));
                        tokio::pin!(run_fut);

                        loop {
                            tokio::select! {
                                res = &mut run_fut => break res,
                                maybe_ev = ev_rx.recv() => {
                                    if let Some(ev) = maybe_ev {
                                        emit_event_notification(&mut writer, &ev).await?;
                                    }
                                }
                            }
                        }
                    };
                    while let Ok(ev) = ev_rx.try_recv() {
                        emit_event_notification(&mut writer, &ev).await?;
                    }

                    match turn_res {
                        Ok(answer) => RpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: Some(json!({
                                "final_text": answer,
                                "meter": agent.meter().format_line()
                            })),
                            error: None,
                        },
                        Err(e) => err_resp(id, -32002, e),
                    }
                }
            }
            "shutdown" => {
                should_exit = true;
                RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({ "ok": true })),
                    error: None,
                }
            }
            other => err_resp(id, -32601, format!("method not found: {other}")),
        };

        if !is_notification {
            write_json_line(&mut writer, &resp).await?;
        }
        if should_exit {
            break;
        }
    }
    Ok(())
}

enum LineReadError {
    TooLong,
    Io(std::io::Error),
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, LineReadError> {
    loop {
        let available = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if available.is_empty() {
            return Ok(out.len());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if out.len() + take > max_bytes {
                reader.consume(take);
                return Err(LineReadError::TooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(out.len());
        }
        let len = available.len();
        if out.len() + len > max_bytes {
            reader.consume(len);
            discard_until_newline(reader).await.map_err(LineReadError::Io)?;
            return Err(LineReadError::TooLong);
        }
        out.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn discard_until_newline<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> std::io::Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(nl_pos + 1);
            return Ok(());
        }
        let len = available.len();
        reader.consume(len);
    }
}

fn build_agent_loop(
    paths: &AppPaths,
    wire: &Arc<WireClient>,
    session_id: &str,
    workspace: PathBuf,
    goal: String,
    sandbox: SandboxConfig,
    trust_hooks: bool,
) -> Result<AgentLoop, String> {
    validate_session_id(session_id).map_err(|e| e.to_string())?;
    let blobs = BlobStore::new(&paths.blobs_dir).map_err(|e| e.to_string())?;
    let tree = SessionTree::open_or_create(&paths.sessions_dir, session_id)
        .map_err(|e| e.to_string())?;
    let ledger = ToolReceiptLedger::open_or_create(
        paths.state_dir.join(format!("{session_id}.receipts.jsonl")),
    )
    .map_err(|e| e.to_string())?;
    let task_state_path = paths.state_dir.join(format!("{session_id}.task.json"));
    let state = TaskState::load_or_create(&task_state_path, session_id, &goal)
        .map_err(|e| e.to_string())?;
    let hooks = HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
    let identity = AttemptIdentity::new(session_id, "run_1", "turn_1");
    let ctx = Arc::new(ExecContext::new(
        workspace,
        SandboxPolicy::WorkspaceWrite,
        sandbox,
        hooks,
        blobs,
        tree,
        ledger,
        state,
        identity.attempt_id.clone(),
    ));
    Ok(AgentLoop::new(wire.clone(), ctx, identity, Some(task_state_path)))
}

async fn emit_event_notification<W: AsyncWrite + Unpin>(
    writer: &mut W,
    ev: &AgentEvent,
) -> Result<(), String> {
    let notif = match ev {
        AgentEvent::TextDelta(d) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/delta",
            params: json!({ "delta": d }),
        },
        AgentEvent::ToolStart { name, id } => RpcNotification {
            jsonrpc: "2.0",
            method: "tool/start",
            params: json!({ "name": name, "id": id }),
        },
        AgentEvent::ToolEnd {
            name,
            id,
            is_error,
            output,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "tool/end",
            params: json!({ "name": name, "id": id, "is_error": is_error, "output": output }),
        },
        AgentEvent::MeterLine(line) => RpcNotification {
            jsonrpc: "2.0",
            method: "meter/update",
            params: json!({ "meter": line }),
        },
        AgentEvent::TurnDone {
            final_text,
            turns,
            meter_line,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/done",
            params: json!({ "final_text": final_text, "turns": turns, "meter": meter_line }),
        },
        AgentEvent::Error(e) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/error",
            params: json!({ "error": e }),
        },
    };
    write_json_line(writer, &notif).await
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    val: &T,
) -> Result<(), String> {
    let mut line = serde_json::to_string(val).map_err(|e| e.to_string())?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

fn err_resp(id: Value, code: i32, message: String) -> RpcResponse {
    RpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(RpcErrorObj { code, message }),
    }
}
