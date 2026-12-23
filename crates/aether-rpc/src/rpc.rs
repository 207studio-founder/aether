use crate::config::AppPaths;
use aether_agent::limits::{parse_json_u32_limit, parse_json_u64_limit};
use aether_agent::{
    load_media_attachments, AgentConfig, AgentEvent, AgentLoop, EffortMode, TURN_CANCELLED_ERR,
    TURN_CANCEL_UNCONFIRMED_PREFIX,
};
use aether_auth::{AccountPool, AccountRecord, AuthMethod, BillingPolicy, TokenSet};
use aether_core::{
    current_live_rss_bytes, current_rss_bytes, turn_zero_overhead_tokens, validate_session_id,
    AttemptIdentity, BlobStore, CompactionPolicy, SessionTree, TaskState, ToolReceiptLedger, Usage,
    SYSTEM_PROMPT,
};
use aether_exec::{
    builtin_manifests, ApprovalDecision, ApprovalFn, CancelScope, ExecContext, HookRunner,
    SandboxConfig, SandboxPolicy, SupervisorLauncher,
};
use aether_wire::WireClient;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use uuid::Uuid;

fn default_cli_supervisor() -> SupervisorLauncher {
    #[cfg(test)]
    {
        SupervisorLauncher::resolve_default()
    }
    #[cfg(not(test))]
    {
        SupervisorLauncher::resolve_for_cli_binary()
    }
}

const MAX_RPC_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_MEDIA_BYTES: usize = 4 * 1024 * 1024;
const MAX_MEDIA_ITEMS: usize = 8;
const CANCEL_WAIT_MS: u64 = 2500;
const SHUTDOWN_CANCEL_WAIT_MS: u64 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcLimits {
    pub default_max_turns: Option<u64>,
    pub default_max_tokens: Option<u32>,
    pub default_shell_timeout_s: Option<u64>,
    pub max_rpc_line_bytes: Option<usize>,
    pub effort_mode: EffortMode,
    pub cleanup_on_eof: bool,
}

impl Default for RpcLimits {
    fn default() -> Self {
        Self {
            default_max_turns: None,
            default_max_tokens: None,
            default_shell_timeout_s: None,
            max_rpc_line_bytes: Some(MAX_RPC_LINE_BYTES),
            effort_mode: EffortMode::Fixed,
            cleanup_on_eof: false,
        }
    }
}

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

type PendingApprovals = Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>>;

struct SessionEntry {
    agent: Arc<Mutex<AgentLoop>>,
    system_prompt: Option<String>,
    sandbox_policy: SandboxPolicy,
    require_approval: bool,
}

struct TurnCompletion {
    req_id: Value,
    is_notification: bool,
    session_id: String,
    cancel_scope: CancelScope,
    outcome: Result<TurnSummary, String>,
}

struct TurnSummary {
    final_text: String,
    meter: String,
    turns: u64,
    usage: Usage,
    context_tokens: u64,
    cost_usd: f64,
}

struct ActiveTurn {
    session_id: String,
    cancel_tx: watch::Sender<bool>,
    steer_tx: mpsc::Sender<String>,
}

pub async fn run_rpc_stdio(
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    default_workspace: PathBuf,
    sandbox: SandboxConfig,
    trust_hooks: bool,
    limits: RpcLimits,
) -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_streams_with_limits(
        stdin,
        stdout,
        paths,
        pool,
        wire,
        default_workspace,
        sandbox,
        trust_hooks,
        limits,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn serve_streams<R, W>(
    reader: R,
    writer: W,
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
    serve_streams_with_limits(
        reader,
        writer,
        paths,
        pool,
        wire,
        default_workspace,
        sandbox,
        trust_hooks,
        RpcLimits::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_streams_with_limits<R, W>(
    reader: R,
    mut writer: W,
    paths: AppPaths,
    pool: Arc<AccountPool>,
    wire: Arc<WireClient>,
    default_workspace: PathBuf,
    sandbox: SandboxConfig,
    trust_hooks: bool,
    limits: RpcLimits,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut sessions: HashMap<String, SessionEntry> = HashMap::new();
    let mut created_sessions: HashSet<String> = HashSet::new();
    let pending_approvals: PendingApprovals = Arc::new(Mutex::new(HashMap::new()));
    let (notif_tx, mut notif_rx) = mpsc::channel::<RpcNotification>(128);
    let (done_tx, mut done_rx) = mpsc::channel::<TurnCompletion>(4);
    let mut active_turn: Option<ActiveTurn> = None;
    let mut line_bytes = Vec::new();

    loop {
        tokio::select! {
            maybe_notif = notif_rx.recv() => {
                if let Some(notif) = maybe_notif {
                    write_json_line(&mut writer, &notif).await?;
                }
                continue;
            }
            maybe_done = done_rx.recv() => {
                if let Some(done) = maybe_done {
                    while let Ok(notif) = notif_rx.try_recv() {
                        write_json_line(&mut writer, &notif).await?;
                    }
                    active_turn = None;
                    let outcome_notif = turn_outcome_notification(&done);
                    write_json_line(&mut writer, &outcome_notif).await?;
                    if !done.is_notification {
                        let resp = turn_completion_response(&done);
                        write_json_line(&mut writer, &resp).await?;
                    }
                }
                continue;
            }
            read_res = read_bounded_line(&mut reader, &mut line_bytes, limits.max_rpc_line_bytes) => {
                match read_res {
                    Ok(0) => {
                        if let Some(active) = active_turn.take() {
                            let _ = active.cancel_tx.send(true);
                            deny_all_pending(&pending_approvals, "rpc stream closed").await;
                            let _ = await_turn_completion(
                                &mut writer,
                                &mut notif_rx,
                                &mut done_rx,
                                Duration::from_millis(SHUTDOWN_CANCEL_WAIT_MS),
                            )
                            .await;
                        }
                        if limits.cleanup_on_eof {
                            sessions.clear();
                            archive_temp_sessions(&paths, &created_sessions);
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(LineReadError::TooLong) => {
                        line_bytes.clear();
                        let limit_desc = limits
                            .max_rpc_line_bytes
                            .map(|n| format!("{n} byte"))
                            .unwrap_or_else(|| "configured".into());
                        write_json_line(
                            &mut writer,
                            &err_resp(
                                Value::Null,
                                -32600,
                                format!("request line exceeded {limit_desc} limit"),
                            ),
                        )
                        .await?;
                        continue;
                    }
                    Err(LineReadError::Io(e)) => return Err(e.to_string()),
                }
            }
        }

        let line_owned = std::mem::take(&mut line_bytes);
        let line = match std::str::from_utf8(&line_owned) {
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
            "initialize" => {
                let idle_timeout_ms = wire.stream_idle_timeout().map(|d| d.as_millis() as u64);
                let idle_timeout_s = wire.stream_idle_timeout().map(|d| d.as_secs().max(1));
                RpcResponse {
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
                            "system_prompt": true,
                            "reasoning_effort": true,
                            "turn_cancel": true,
                            "turn_steer": true,
                            "interactive_approval": true,
                            "structured_usage": true,
                            "sandbox_policy": true,
                            "external_mcp": false,
                            "skills": false,
                            "auto_compaction": true,
                            "media_attachments": true,
                            "auth_management": true,
                            "billing_isolation": true,
                            "configurable_limits": true,
                            "turn_outcome": true,
                            "kv_cache_monitor": true,
                            "cleanup_on_eof": limits.cleanup_on_eof,
                            "server_metrics": true,
                            "transports": ["direct_http", "json_rpc", "stream_json", "acp", "pty"]
                        },
                        "limits": {
                            "default_max_turns": limits.default_max_turns,
                            "default_max_tokens": limits.default_max_tokens,
                            "default_shell_timeout_s": limits.default_shell_timeout_s,
                            "max_rpc_line_bytes": limits.max_rpc_line_bytes,
                            "stream_idle_timeout_s": idle_timeout_s,
                            "stream_idle_timeout_ms": idle_timeout_ms
                        }
                    })),
                    error: None,
                }
            }
            "server/metrics" => RpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "sessions": sessions.len(),
                    "active_turn": active_turn.is_some(),
                    "live_rss_bytes": current_live_rss_bytes(),
                    "peak_rss_bytes": current_rss_bytes(),
                    "cleanup_on_eof": limits.cleanup_on_eof,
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
            "auth/providers" => {
                let mut list: Vec<Value> = pool
                    .specs()
                    .values()
                    .map(|s| {
                        json!({
                            "id": s.id,
                            "wire": s.wire,
                            "default_model": s.default_model,
                            "supports_oauth_pkce": s.auth_url.is_some(),
                            "supports_oauth_device": s.device_url.is_some(),
                            "supports_api_key": true,
                        })
                    })
                    .collect();
                list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(Value::Array(list)),
                    error: None,
                }
            }
            "auth/add_key" => {
                let provider = non_empty_str(req.params.get("provider"));
                let api_key = non_empty_str(req.params.get("api_key"))
                    .or_else(|| non_empty_str(req.params.get("key")));
                let label = non_empty_str(req.params.get("label"))
                    .unwrap_or_else(|| "default".to_string());
                match (provider, api_key) {
                    (Some(prov), Some(key_val)) => {
                        if pool.spec(&prov).is_none() {
                            err_resp(id, -32602, format!("unknown provider: {prov}"))
                        } else {
                            let acct_id = format!(
                                "{prov}-{}",
                                &Uuid::new_v4().simple().to_string()[..6]
                            );
                            match pool.add_or_update(AccountRecord {
                                id: acct_id.clone(),
                                provider: prov.clone(),
                                label: label.clone(),
                                method: AuthMethod::ApiKey,
                                token: Some(TokenSet {
                                    access_token: key_val,
                                    refresh_token: None,
                                    expires_at_epoch_s: None,
                                    token_type: Some("Bearer".into()),
                                    scope: None,
                                }),
                                external_cmd: None,
                                model_override: None,
                                oauth_client_id: None,
                            }) {
                                Ok(()) => RpcResponse {
                                    jsonrpc: "2.0",
                                    id,
                                    result: Some(json!({
                                        "id": acct_id,
                                        "provider": prov,
                                        "label": label,
                                        "method": "api_key",
                                    })),
                                    error: None,
                                },
                                Err(e) => err_resp(id, -32000, format!("failed to save credentials: {e}")),
                            }
                        }
                    }
                    _ => err_resp(id, -32602, "provider and non-empty api_key are required".into()),
                }
            }
            "auth/remove" => {
                match non_empty_str(req.params.get("id")) {
                    Some(acct_id) => match pool.remove(&acct_id) {
                        Ok(removed) => RpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: Some(json!({ "ok": true, "removed": removed })),
                            error: None,
                        },
                        Err(e) => err_resp(id, -32000, format!("failed to remove account: {e}")),
                    },
                    None => err_resp(id, -32602, "id is required".into()),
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
                            "billing_class": s.billing_class,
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
                    .unwrap_or_else(|| format!("s-{}", &Uuid::new_v4().simple().to_string()[..8]));
                if let Err(e) = validate_session_id(&sid) {
                    err_resp(id, -32602, e.to_string())
                } else {
                    match parse_sandbox_policy(req.params.get("sandbox_policy").and_then(Value::as_str)) {
                        Err(e) => err_resp(id, -32602, e),
                        Ok(sandbox_policy) => {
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
                            let system_prompt = non_empty_str(req.params.get("system_prompt"));
                            let require_approval = req
                                .params
                                .get("require_approval")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let approver = if require_approval {
                                Some(make_rpc_approver(
                                    sid.clone(),
                                    notif_tx.clone(),
                                    pending_approvals.clone(),
                                ))
                            } else {
                                None
                            };
                            match build_agent_loop(
                                &paths,
                                &wire,
                                &sid,
                                ws,
                                goal,
                                sandbox,
                                sandbox_policy,
                                trust_hooks,
                                approver,
                                limits,
                            ) {
                                Ok(agent) => {
                                    sessions.insert(
                                        sid.clone(),
                                        SessionEntry {
                                            agent: Arc::new(Mutex::new(agent)),
                                            system_prompt,
                                            sandbox_policy,
                                            require_approval,
                                        },
                                    );
                                    created_sessions.insert(sid.clone());
                                    RpcResponse {
                                        jsonrpc: "2.0",
                                        id,
                                        result: Some(json!({
                                            "session_id": sid,
                                            "sandbox_policy": sandbox_policy_name(sandbox_policy),
                                            "require_approval": require_approval,
                                        })),
                                        error: None,
                                    }
                                }
                                Err(e) => err_resp(id, -32000, e),
                            }
                        }
                    }
                }
            }
            "session/tree" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else if active_turn.as_ref().is_some_and(|a| a.session_id == sid) {
                    err_resp(id, -32003, "cannot inspect session while turn is active".into())
                } else if let Some(entry) = sessions.get(sid) {
                    let agent = entry.agent.lock().await;
                    let rendered = agent.executor().context().tree.lock().unwrap().render_tree();
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({ "tree": rendered })),
                        error: None,
                    }
                } else if session_exists_on_disk(&paths, sid) {
                    match SessionTree::open_or_create(&paths.sessions_dir, sid) {
                        Ok(tree) => RpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: Some(json!({ "tree": tree.render_tree() })),
                            error: None,
                        },
                        Err(e) => err_resp(id, -32000, e.to_string()),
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
                } else if active_turn.as_ref().is_some_and(|a| a.session_id == sid) {
                    err_resp(id, -32003, "cannot inspect session while turn is active".into())
                } else if let Some(entry) = sessions.get(sid) {
                    let agent = entry.agent.lock().await;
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
                } else if session_exists_on_disk(&paths, sid) {
                    match SessionTree::open_or_create(&paths.sessions_dir, sid)
                        .and_then(|mut tree| tree.rewind(target, note))
                    {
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
                } else if active_turn.as_ref().is_some_and(|a| a.session_id == sid) {
                    err_resp(id, -32003, "cannot inspect session while turn is active".into())
                } else if let Some(entry) = sessions.get(sid) {
                    let agent = entry.agent.lock().await;
                    let st = agent.executor().context().task_state.lock().unwrap().clone();
                    let capsule = st.render_handoff_capsule(2000);
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({ "state": st, "handoff_capsule": capsule })),
                        error: None,
                    }
                } else if session_exists_on_disk(&paths, sid) {
                    let task_state_path = paths.state_dir.join(format!("{sid}.task.json"));
                    match TaskState::load_or_create(&task_state_path, sid, "") {
                        Ok(st) => {
                            let capsule = st.render_handoff_capsule(2000);
                            RpcResponse {
                                jsonrpc: "2.0",
                                id,
                                result: Some(json!({ "state": st, "handoff_capsule": capsule })),
                                error: None,
                            }
                        }
                        Err(e) => err_resp(id, -32000, e.to_string()),
                    }
                } else {
                    err_resp(id, -32602, format!("unknown session: {sid}"))
                }
            }
            "approval/respond" => {
                let approval_id = req
                    .params
                    .get("approval_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let allow = req.params.get("allow").and_then(Value::as_bool);
                let reason = non_empty_str(req.params.get("reason"));
                match allow {
                    Some(allow) if !approval_id.is_empty() => {
                        let sender = pending_approvals.lock().await.remove(approval_id);
                        if let Some(tx) = sender {
                            let _ = tx.send(ApprovalDecision { allow, reason });
                            RpcResponse {
                                jsonrpc: "2.0",
                                id,
                                result: Some(json!({ "ok": true })),
                                error: None,
                            }
                        } else {
                            err_resp(id, -32602, format!("unknown approval_id: {approval_id}"))
                        }
                    }
                    _ => err_resp(id, -32602, "approval_id and allow(bool) are required".into()),
                }
            }
            "turn/cancel" => {
                let target_sid = non_empty_str(req.params.get("session_id"));
                let matches_active = active_turn
                    .as_ref()
                    .is_some_and(|a| target_sid.as_deref().is_none_or(|s| s == a.session_id));
                if matches_active {
                    let active = active_turn.take().unwrap();
                    let _ = active.cancel_tx.send(true);
                    deny_all_pending(&pending_approvals, "turn cancelled").await;
                    match await_turn_completion(
                        &mut writer,
                        &mut notif_rx,
                        &mut done_rx,
                        Duration::from_millis(CANCEL_WAIT_MS),
                    )
                    .await?
                    {
                        Some(done) => {
                            let outcome_notif = turn_outcome_notification(&done);
                            write_json_line(&mut writer, &outcome_notif).await?;
                            if !done.is_notification {
                                let resp = turn_completion_response(&done);
                                write_json_line(&mut writer, &resp).await?;
                            }
                            match &done.outcome {
                                Err(e) if e == TURN_CANCELLED_ERR => RpcResponse {
                                    jsonrpc: "2.0",
                                    id,
                                    result: Some(json!({
                                        "ok": true,
                                        "cancelled": true,
                                        "termination_confirmed": true,
                                        "termination_scope": done.cancel_scope.as_str(),
                                        "full_tree_verified": done.cancel_scope.full_tree_verified()
                                    })),
                                    error: None,
                                },
                                Err(e) if e.starts_with(TURN_CANCEL_UNCONFIRMED_PREFIX) => {
                                    err_resp(id, -32005, e.clone())
                                }
                                Ok(_) => RpcResponse {
                                    jsonrpc: "2.0",
                                    id,
                                    result: Some(json!({
                                        "ok": true,
                                        "cancelled": false,
                                        "termination_confirmed": true,
                                        "already_completed": true
                                    })),
                                    error: None,
                                },
                                Err(e) => RpcResponse {
                                    jsonrpc: "2.0",
                                    id,
                                    result: Some(json!({
                                        "ok": true,
                                        "cancelled": false,
                                        "termination_confirmed": true,
                                        "error": e
                                    })),
                                    error: None,
                                },
                            }
                        }
                        None => {
                            active_turn = Some(active);
                            err_resp(
                                id,
                                -32005,
                                "turn cancellation requested but termination not confirmed within timeout"
                                    .into(),
                            )
                        }
                    }
                } else {
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({
                            "ok": true,
                            "cancelled": false,
                            "termination_confirmed": true
                        })),
                        error: None,
                    }
                }
            }
            "turn/steer" => {
                let text = non_empty_str(req.params.get("text"))
                    .or_else(|| non_empty_str(req.params.get("message")))
                    .or_else(|| non_empty_str(req.params.get("prompt")));
                let target_sid = non_empty_str(req.params.get("session_id"));
                match text {
                    None => err_resp(id, -32602, "non-empty text is required for turn/steer".into()),
                    Some(steer_text) => {
                        let matched = active_turn.as_ref().filter(|a| {
                            target_sid.as_deref().is_none_or(|s| s == a.session_id)
                        });
                        if let Some(active) = matched {
                            match active.steer_tx.try_send(steer_text) {
                                Ok(()) => RpcResponse {
                                    jsonrpc: "2.0",
                                    id,
                                    result: Some(json!({
                                        "ok": true,
                                        "queued": true,
                                        "session_id": active.session_id,
                                    })),
                                    error: None,
                                },
                                Err(_) => err_resp(
                                    id,
                                    -32003,
                                    "turn steer queue is full or unavailable".into(),
                                ),
                            }
                        } else {
                            err_resp(id, -32003, "no matching active turn to steer".into())
                        }
                    }
                }
            }
            "turn/run" => {
                let sid = req.params.get("session_id").and_then(Value::as_str).unwrap_or("");
                if active_turn.is_some() {
                    err_resp(id, -32003, "another turn is already active".into())
                } else if let Err(e) = validate_session_id(sid) {
                    err_resp(id, -32602, e.to_string())
                } else {
                    let raw_prompt = req.params.get("prompt").and_then(Value::as_str).unwrap_or("").to_string();
                    let provider = req
                        .params
                        .get("provider")
                        .and_then(Value::as_str)
                        .unwrap_or("openai")
                        .to_string();
                    let model = req
                        .params
                        .get("model")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                        .or_else(|| pool.spec(&provider).map(|s| s.default_model.clone()))
                        .unwrap_or_else(|| "gpt-6.1-terra".into());
                    let reasoning_effort = non_empty_str(req.params.get("reasoning_effort"))
                        .or_else(|| non_empty_str(req.params.get("effort")));
                    let service_tier = non_empty_str(req.params.get("service_tier"));
                    let billing_policy = match req.params.get("billing_mode").and_then(Value::as_str) {
                        None | Some("") | Some("isolated") | Some("strict_isolated") => {
                            Ok(BillingPolicy::StrictIsolated)
                        }
                        Some("subscription") | Some("subscription_only") => {
                            Ok(BillingPolicy::SubscriptionOnly)
                        }
                        Some("metered") | Some("metered_only") | Some("api_key") => {
                            Ok(BillingPolicy::MeteredOnly)
                        }
                        Some(other) => Err(format!(
                            "unsupported billing_mode '{other}': expected 'subscription', 'metered', or 'isolated'"
                        )),
                    };
                    let billing_policy = match billing_policy {
                        Ok(bp) => bp,
                        Err(msg) => {
                            if !is_notification {
                                write_json_line(&mut writer, &err_resp(id, -32602, msg)).await?;
                            }
                            continue;
                        }
                    };
                    let parsed_limits = (|| -> Result<_, String> {
                        let max_turns = parse_json_u64_limit(
                            req.params.get("max_turns"),
                            "max_turns",
                            limits.default_max_turns,
                        )?;
                        let max_tokens = parse_json_u32_limit(
                            req.params.get("max_tokens"),
                            "max_tokens",
                            limits.default_max_tokens,
                        )?;
                        let shell_timeout_s = parse_json_u64_limit(
                            req.params.get("shell_timeout_s"),
                            "shell_timeout_s",
                            limits.default_shell_timeout_s,
                        )?;
                        let stream_idle_timeout_s = match req.params.get("stream_idle_timeout_s") {
                            None => None,
                            val => Some(parse_json_u64_limit(val, "stream_idle_timeout_s", None)?),
                        };
                        Ok((max_turns, max_tokens, shell_timeout_s, stream_idle_timeout_s))
                    })();

                    let (max_turns, max_tokens, shell_timeout_s, stream_idle_timeout_s) =
                        match parsed_limits {
                            Ok(vals) => vals,
                            Err(msg) => {
                                if !is_notification {
                                    write_json_line(&mut writer, &err_resp(id, -32602, msg)).await?;
                                }
                                continue;
                            }
                        };

                    let turn_id = non_empty_str(req.params.get("turn_id"));
                    let turn_system_prompt = non_empty_str(req.params.get("system_prompt"));
                    let compaction_threshold_tokens = req
                        .params
                        .get("compaction_threshold_tokens")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .or(Some(80_000));

                    let (media_blocks, effective_prompt) = match parse_turn_media(&req.params, &raw_prompt, &provider) {
                        Ok(pair) => pair,
                        Err(e) => {
                            if !is_notification {
                                write_json_line(&mut writer, &err_resp(id, -32602, e)).await?;
                            }
                            continue;
                        }
                    };

                    if !sessions.contains_key(sid) {
                        let sandbox_policy = match parse_sandbox_policy(
                            req.params.get("sandbox_policy").and_then(Value::as_str),
                        ) {
                            Ok(p) => p,
                            Err(e) => {
                                if !is_notification {
                                    write_json_line(&mut writer, &err_resp(id, -32602, e)).await?;
                                }
                                continue;
                            }
                        };
                        let require_approval = req
                            .params
                            .get("require_approval")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let approver = if require_approval {
                            Some(make_rpc_approver(
                                sid.to_string(),
                                notif_tx.clone(),
                                pending_approvals.clone(),
                            ))
                        } else {
                            None
                        };
                        match build_agent_loop(
                            &paths,
                            &wire,
                            sid,
                            default_workspace.clone(),
                            effective_prompt.clone(),
                            sandbox,
                            sandbox_policy,
                            trust_hooks,
                            approver,
                            limits,
                        ) {
                            Ok(a) => {
                                sessions.insert(
                                    sid.to_string(),
                                    SessionEntry {
                                        agent: Arc::new(Mutex::new(a)),
                                        system_prompt: turn_system_prompt.clone(),
                                        sandbox_policy,
                                        require_approval,
                                    },
                                );
                                created_sessions.insert(sid.to_string());
                            }
                            Err(e) => {
                                if !is_notification {
                                    write_json_line(&mut writer, &err_resp(id, -32000, e)).await?;
                                }
                                continue;
                            }
                        }
                    }

                    let entry = sessions.get(sid).unwrap();
                    let _ = entry.sandbox_policy;
                    let _ = entry.require_approval;
                    let effective_system_prompt = turn_system_prompt.or_else(|| entry.system_prompt.clone());
                    let cfg = AgentConfig {
                        provider,
                        model,
                        billing_policy,
                        max_turns,
                        max_tokens,
                        reasoning_effort,
                        service_tier,
                        stream_idle_timeout_s,
                        system_prompt: effective_system_prompt,
                        turn_id,
                        compaction_threshold_tokens,
                        compaction: CompactionPolicy::default(),
                    };

                    let agent_arc = entry.agent.clone();
                    let sid_owned = sid.to_string();
                    let (cancel_tx, cancel_rx) = watch::channel(false);
                    let (steer_tx, steer_rx) = mpsc::channel::<String>(32);
                    let (ev_tx, mut ev_rx) = mpsc::channel::<AgentEvent>(64);
                    let notif_fwd = notif_tx.clone();
                    let sid_notif = sid_owned.clone();
                    let fwd_handle = tokio::spawn(async move {
                        while let Some(ev) = ev_rx.recv().await {
                            let notif = event_to_notification(&sid_notif, &ev);
                            if notif_fwd.send(notif).await.is_err() {
                                break;
                            }
                        }
                    });
                    let done_tx_turn = done_tx.clone();
                    active_turn = Some(ActiveTurn {
                        session_id: sid_owned.clone(),
                        cancel_tx,
                        steer_tx,
                    });
                    let restore_shell_timeout_s = limits.default_shell_timeout_s;
                    tokio::spawn(async move {
                        let (outcome, cancel_scope) = {
                            let mut agent = agent_arc.lock().await;
                            let _shell_timeout_guard = ShellTimeoutGuard::apply(
                                agent.executor().context(),
                                shell_timeout_s,
                                restore_shell_timeout_s,
                            );
                            let res = agent
                                .run_turn_cancellable_with_steer(
                                    &cfg,
                                    &effective_prompt,
                                    media_blocks,
                                    Some(ev_tx),
                                    Some(cancel_rx),
                                    Some(steer_rx),
                                )
                                .await;
                            let scope = agent.last_cancel_scope();
                            let out = match res {
                                Ok(answer) => Ok(TurnSummary {
                                    final_text: answer,
                                    meter: agent.meter().format_line(),
                                    turns: agent.meter().turns,
                                    usage: agent.last_turn_usage(),
                                    context_tokens: agent.meter().active_context_tokens,
                                    cost_usd: agent.meter().estimated_cost_usd(),
                                }),
                                Err(e) => Err(e),
                            };
                            (out, scope)
                        };
                        let _ = fwd_handle.await;
                        let _ = done_tx_turn
                            .send(TurnCompletion {
                                req_id: id,
                                is_notification,
                                session_id: sid_owned,
                                cancel_scope,
                                outcome,
                            })
                            .await;
                    });
                    continue;
                }
            }
            "shutdown" => {
                let mut shutdown_error: Option<String> = None;
                if let Some(active) = active_turn.take() {
                    let _ = active.cancel_tx.send(true);
                    deny_all_pending(&pending_approvals, "shutdown requested").await;
                    match await_turn_completion(
                        &mut writer,
                        &mut notif_rx,
                        &mut done_rx,
                        Duration::from_millis(SHUTDOWN_CANCEL_WAIT_MS),
                    )
                    .await?
                    {
                        Some(done) => {
                            if let Err(e) = &done.outcome {
                                if e.starts_with(TURN_CANCEL_UNCONFIRMED_PREFIX) {
                                    shutdown_error = Some(e.clone());
                                }
                            }
                            if !done.is_notification {
                                let resp = turn_completion_response(&done);
                                write_json_line(&mut writer, &resp).await?;
                            }
                        }
                        None => {
                            shutdown_error = Some(
                                "shutdown requested but active turn termination not confirmed within timeout"
                                    .into(),
                            );
                        }
                    }
                }
                should_exit = true;
                if let Some(err_msg) = shutdown_error {
                    err_resp(id, -32005, err_msg)
                } else {
                    RpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(json!({ "ok": true })),
                        error: None,
                    }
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

async fn await_turn_completion<W: AsyncWrite + Unpin>(
    writer: &mut W,
    notif_rx: &mut mpsc::Receiver<RpcNotification>,
    done_rx: &mut mpsc::Receiver<TurnCompletion>,
    timeout_dur: Duration,
) -> Result<Option<TurnCompletion>, String> {
    let deadline = tokio::time::Instant::now() + timeout_dur;
    loop {
        enum WaitStep {
            Notif(Option<RpcNotification>),
            Done(Option<TurnCompletion>),
            TimedOut,
        }
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Ok(None);
        }
        let step = tokio::select! {
            n = notif_rx.recv() => WaitStep::Notif(n),
            d = tokio::time::timeout(rem, done_rx.recv()) => match d {
                Ok(done) => WaitStep::Done(done),
                Err(_) => WaitStep::TimedOut,
            },
        };
        match step {
            WaitStep::Notif(Some(notif)) => {
                write_json_line(writer, &notif).await?;
            }
            WaitStep::Notif(None) => {}
            WaitStep::Done(maybe_done) => {
                while let Ok(notif) = notif_rx.try_recv() {
                    write_json_line(writer, &notif).await?;
                }
                return Ok(maybe_done);
            }
            WaitStep::TimedOut => return Ok(None),
        }
    }
}

pub fn outcome_error_code(err: &str) -> i32 {
    if err == TURN_CANCELLED_ERR {
        -32004
    } else if err.starts_with(TURN_CANCEL_UNCONFIRMED_PREFIX) {
        -32005
    } else {
        -32002
    }
}

fn stop_reason_for_error(err: &str) -> &'static str {
    if err == TURN_CANCELLED_ERR {
        "cancelled"
    } else if err.starts_with(TURN_CANCEL_UNCONFIRMED_PREFIX) {
        "cancel_unconfirmed"
    } else if err.contains("exceeded max_turns") {
        "max_turns"
    } else {
        "error"
    }
}

fn turn_outcome_notification(done: &TurnCompletion) -> RpcNotification {
    match &done.outcome {
        Ok(summary) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/outcome",
            params: json!({
                "session_id": done.session_id,
                "success": true,
                "stop_reason": "completed",
                "turns": summary.turns,
            }),
        },
        Err(e) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/outcome",
            params: json!({
                "session_id": done.session_id,
                "success": false,
                "stop_reason": stop_reason_for_error(e),
                "error": e,
            }),
        },
    }
}

fn archive_temp_sessions(paths: &AppPaths, sids: &HashSet<String>) {
    if sids.is_empty() {
        return;
    }
    let sessions_archive = paths.sessions_dir.join("archived");
    let state_archive = paths.state_dir.join("archived");
    let _ = std::fs::create_dir_all(&sessions_archive);
    let _ = std::fs::create_dir_all(&state_archive);
    for sid in sids {
        let sess_src = paths.sessions_dir.join(format!("{sid}.jsonl"));
        if sess_src.exists() {
            let _ = std::fs::rename(&sess_src, sessions_archive.join(format!("{sid}.jsonl")));
        }
        for suffix in ["task.json", "receipts.jsonl", "usage.jsonl"] {
            let src = paths.state_dir.join(format!("{sid}.{suffix}"));
            if src.exists() {
                let _ = std::fs::rename(&src, state_archive.join(format!("{sid}.{suffix}")));
            }
        }
    }
}

fn turn_completion_response(done: &TurnCompletion) -> RpcResponse {
    match &done.outcome {
        Ok(summary) => RpcResponse {
            jsonrpc: "2.0",
            id: done.req_id.clone(),
            result: Some(json!({
                "session_id": done.session_id,
                "success": true,
                "stop_reason": "completed",
                "final_text": summary.final_text,
                "meter": summary.meter,
                "turns": summary.turns,
                "context_tokens": summary.context_tokens,
                "cost_usd": summary.cost_usd,
                "usage": {
                    "input_tokens": summary.usage.input_tokens,
                    "output_tokens": summary.usage.output_tokens,
                    "cache_read_tokens": summary.usage.cache_read_tokens,
                    "cache_write_tokens": summary.usage.cache_write_tokens,
                }
            })),
            error: None,
        },
        Err(e) => err_resp(done.req_id.clone(), outcome_error_code(e), e.clone()),
    }
}

fn make_rpc_approver(
    session_id: String,
    notif_tx: mpsc::Sender<RpcNotification>,
    pending: PendingApprovals,
) -> ApprovalFn {
    Arc::new(move |tool: String, arguments: Value| {
        let session_id = session_id.clone();
        let notif_tx = notif_tx.clone();
        let pending = pending.clone();
        Box::pin(async move {
            let approval_id = format!("apr_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let (tx, rx) = oneshot::channel();
            pending.lock().await.insert(approval_id.clone(), tx);
            let notif = RpcNotification {
                jsonrpc: "2.0",
                method: "approval/request",
                params: json!({
                    "approval_id": approval_id,
                    "session_id": session_id,
                    "tool": tool,
                    "arguments": arguments,
                }),
            };
            if notif_tx.send(notif).await.is_err() {
                pending.lock().await.remove(&approval_id);
                return Err("rpc notification channel closed".into());
            }
            match rx.await {
                Ok(decision) => Ok(decision),
                Err(_) => Ok(ApprovalDecision {
                    allow: false,
                    reason: Some("approval channel closed".into()),
                }),
            }
        })
    })
}

async fn deny_all_pending(pending: &PendingApprovals, reason: &str) {
    let entries: Vec<oneshot::Sender<ApprovalDecision>> = {
        let mut guard = pending.lock().await;
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in entries {
        let _ = tx.send(ApprovalDecision {
            allow: false,
            reason: Some(reason.to_string()),
        });
    }
}

fn parse_sandbox_policy(raw: Option<&str>) -> Result<SandboxPolicy, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("workspace_write") | Some("workspace-write") => Ok(SandboxPolicy::WorkspaceWrite),
        Some("read_only") | Some("read-only") => Ok(SandboxPolicy::ReadOnly),
        Some("full_access") | Some("full-access") => Ok(SandboxPolicy::FullAccess),
        Some(other) => Err(format!("invalid sandbox_policy: {other}")),
    }
}

fn sandbox_policy_name(policy: SandboxPolicy) -> &'static str {
    match policy {
        SandboxPolicy::ReadOnly => "read_only",
        SandboxPolicy::WorkspaceWrite => "workspace_write",
        SandboxPolicy::FullAccess => "full_access",
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn session_exists_on_disk(paths: &AppPaths, sid: &str) -> bool {
    paths.sessions_dir.join(format!("{sid}.jsonl")).exists()
        || paths.state_dir.join(format!("{sid}.task.json")).exists()
}

enum LineReadError {
    TooLong,
    Io(std::io::Error),
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: Option<usize>,
) -> Result<usize, LineReadError> {
    loop {
        let available = reader.fill_buf().await.map_err(LineReadError::Io)?;
        if available.is_empty() {
            return Ok(out.len());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if max_bytes.is_some_and(|limit| out.len() + take > limit) {
                reader.consume(take);
                return Err(LineReadError::TooLong);
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(out.len());
        }
        let len = available.len();
        if max_bytes.is_some_and(|limit| out.len() + len > limit) {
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

#[allow(clippy::too_many_arguments)]
fn build_agent_loop(
    paths: &AppPaths,
    wire: &Arc<WireClient>,
    session_id: &str,
    workspace: PathBuf,
    goal: String,
    sandbox: SandboxConfig,
    sandbox_policy: SandboxPolicy,
    trust_hooks: bool,
    approver: Option<ApprovalFn>,
    limits: RpcLimits,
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
    let task_state_is_new = !task_state_path.exists();
    let state = TaskState::load_or_create(&task_state_path, session_id, &goal)
        .map_err(|e| e.to_string())?;
    if task_state_is_new {
        state.save_atomic(&task_state_path).map_err(|e| e.to_string())?;
    }
    let hooks = HookRunner::load_from_workspace(&workspace, trust_hooks).map_err(|e| e.to_string())?;
    let identity = AttemptIdentity::new(session_id, "run_1", "turn_1");
    let mut ctx = ExecContext::new(
        workspace,
        sandbox_policy,
        sandbox,
        hooks,
        blobs,
        tree,
        ledger,
        state,
        identity.attempt_id.clone(),
    )
    .with_vault_dir(paths.vault_dir.clone())
    .with_supervisor(default_cli_supervisor());
    ctx.set_default_shell_timeout(limits.default_shell_timeout_s);
    if let Some(approver) = approver {
        ctx = ctx.with_approver(approver);
    }
    Ok(AgentLoop::new(
        wire.clone(),
        Arc::new(ctx),
        identity,
        Some(task_state_path),
    )
    .with_effort_mode(limits.effort_mode))
}

struct ShellTimeoutGuard {
    ctx: Arc<ExecContext>,
    restore: Option<u64>,
}

impl ShellTimeoutGuard {
    fn apply(ctx: &Arc<ExecContext>, turn_timeout: Option<u64>, restore: Option<u64>) -> Self {
        ctx.set_default_shell_timeout(turn_timeout);
        Self {
            ctx: ctx.clone(),
            restore,
        }
    }
}

impl Drop for ShellTimeoutGuard {
    fn drop(&mut self) {
        self.ctx.set_default_shell_timeout(self.restore);
    }
}

fn event_to_notification(session_id: &str, ev: &AgentEvent) -> RpcNotification {
    match ev {
        AgentEvent::TextDelta(d) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/delta",
            params: json!({ "session_id": session_id, "delta": d }),
        },
        AgentEvent::ToolStart {
            name,
            id,
            arguments,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "tool/start",
            params: json!({
                "session_id": session_id,
                "name": name,
                "id": id,
                "arguments": arguments
            }),
        },
        AgentEvent::ToolEnd {
            name,
            id,
            is_error,
            output,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "tool/end",
            params: json!({
                "session_id": session_id,
                "name": name,
                "id": id,
                "is_error": is_error,
                "output": output
            }),
        },
        AgentEvent::MeterLine(line) => RpcNotification {
            jsonrpc: "2.0",
            method: "meter/update",
            params: json!({ "session_id": session_id, "meter": line }),
        },
        AgentEvent::Usage {
            provider,
            model,
            effort,
            route_reason,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            context_tokens,
            cost_usd,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "usage/update",
            params: json!({
                "session_id": session_id,
                "provider": provider,
                "model": model,
                "effort": effort,
                "route_reason": route_reason,
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cache_read_tokens": cache_read_tokens,
                "cache_write_tokens": cache_write_tokens,
                "context_tokens": context_tokens,
                "cost_usd": cost_usd,
            }),
        },
        AgentEvent::TurnDone {
            final_text,
            turns,
            meter_line,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/done",
            params: json!({
                "session_id": session_id,
                "final_text": final_text,
                "turns": turns,
                "meter": meter_line
            }),
        },
        AgentEvent::Steered { text, count } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/steered",
            params: json!({
                "session_id": session_id,
                "text": text,
                "count": count,
            }),
        },
        AgentEvent::ContextCompacted {
            before_tokens,
            after_tokens,
            compacted_count,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "context/compacted",
            params: json!({
                "session_id": session_id,
                "before_tokens": before_tokens,
                "after_tokens": after_tokens,
                "compacted_count": compacted_count,
            }),
        },
        AgentEvent::LoopFallback {
            kind,
            stage,
            summary,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/loop_fallback",
            params: json!({
                "session_id": session_id,
                "kind": kind,
                "stage": stage,
                "summary": summary,
            }),
        },
        AgentEvent::DoneCheck {
            passed,
            attempt,
            summary,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/done_check",
            params: json!({
                "session_id": session_id,
                "passed": passed,
                "attempt": attempt,
                "summary": summary,
            }),
        },
        AgentEvent::StreamRetry {
            attempt,
            max_retries,
            wait_ms,
            failover,
            reason,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/stream_retry",
            params: json!({
                "session_id": session_id,
                "attempt": attempt,
                "max_retries": max_retries,
                "wait_ms": wait_ms,
                "failover": failover,
                "reason": reason,
            }),
        },
        AgentEvent::KvCacheMiss {
            step,
            provider,
            model,
            reason,
            expected_cached,
            actual_cached,
            missed_tokens,
            prev_cached,
        } => RpcNotification {
            jsonrpc: "2.0",
            method: "cache/miss",
            params: json!({
                "session_id": session_id,
                "step": step,
                "provider": provider,
                "model": model,
                "reason": reason,
                "expected_cached": expected_cached,
                "actual_cached": actual_cached,
                "missed_tokens": missed_tokens,
                "prev_cached": prev_cached,
            }),
        },
        AgentEvent::Error(e) => RpcNotification {
            jsonrpc: "2.0",
            method: "turn/error",
            params: json!({ "session_id": session_id, "error": e }),
        },
    }
}

fn parse_turn_media(
    params: &Value,
    raw_prompt: &str,
    provider: &str,
) -> Result<(Vec<(String, String)>, String), String> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if let Some(media_val) = params.get("media") {
        let arr = media_val
            .as_array()
            .ok_or_else(|| "media must be an array".to_string())?;
        if arr.len() > MAX_MEDIA_ITEMS {
            return Err(format!("too many media items (max {MAX_MEDIA_ITEMS})"));
        }
        for item in arr {
            let mime = item
                .get("mime_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !matches!(
                mime,
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            ) {
                return Err(format!("unsupported media mime_type: {mime}"));
            }
            let b64 = item
                .get("data_base64")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if b64.is_empty() {
                return Err("media data_base64 cannot be empty".into());
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|_| "invalid base64 in media attachment".to_string())?;
            if decoded.len() > MAX_MEDIA_BYTES {
                return Err(format!(
                    "media attachment exceeded {}MB limit",
                    MAX_MEDIA_BYTES / (1024 * 1024)
                ));
            }
            blocks.push((mime.to_string(), b64.to_string()));
        }
    }

    if let Some(attach_val) = params.get("attachments") {
        let arr = attach_val
            .as_array()
            .ok_or_else(|| "attachments must be an array".to_string())?;
        if arr.len() + blocks.len() > MAX_MEDIA_ITEMS {
            return Err(format!("too many attachments (max {MAX_MEDIA_ITEMS})"));
        }
        let mut paths = Vec::with_capacity(arr.len());
        for entry in arr {
            let p = entry
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "attachment path must be a non-empty string".to_string())?;
            paths.push(PathBuf::from(p));
        }
        let loaded = load_media_attachments(&paths, provider)?;
        blocks.extend(loaded.blocks);
        notes.extend(loaded.notes);
    }

    let effective_prompt = if notes.is_empty() {
        raw_prompt.to_string()
    } else if raw_prompt.trim().is_empty() {
        notes.join("\n")
    } else {
        format!("{raw_prompt}\n\n{}", notes.join("\n"))
    };
    Ok((blocks, effective_prompt))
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
