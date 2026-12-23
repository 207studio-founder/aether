use crate::{rpc, AppPaths};
use aether_agent::EffortMode;
use aether_auth::{
    AccountPool, AccountRecord, AuthMethod, CredentialVault, ProviderAuthSpec, TokenSet, WireKind,
};
use aether_exec::SandboxConfig;
use aether_wire::WireClient;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn rpc_serve_handles_initialize_session_and_turn_over_piped_stdio() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let _ = sock.read(&mut buf).await;
        let sse = concat!(
            "event: response.output_text.delta\ndata: {\"delta\":\"RPC OK\"}\n\n",
            "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":40}}}}\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    });

    let dir = tempdir().unwrap();
    let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
    let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
    let oai = specs.get_mut("openai").unwrap();
    oai.wire = WireKind::OpenAiResponses;
    oai.base_url = format!("http://{addr}/v1");

    let vault = CredentialVault::new(&paths.vault_dir);
    vault
        .upsert_account(AccountRecord {
            id: "oai-1".into(),
            provider: "openai".into(),
            label: "test".into(),
            method: AuthMethod::ApiKey,
            token: Some(TokenSet {
                access_token: "sk-oai-test".into(),
                refresh_token: None,
                expires_at_epoch_s: None,
                token_type: None,
                scope: None,
            }),
            external_cmd: None,
            model_override: None,
            oauth_client_id: None,
        })
        .unwrap();

    let http = reqwest::Client::new();
    let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
    let wire = Arc::new(WireClient::new(http, pool.clone()));

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(
            srv_r,
            srv_w,
            paths,
            pool,
            wire,
            dir.path().to_path_buf(),
            SandboxConfig::None,
            false,
        )
        .await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    let mut pre_reqs = Vec::new();
    pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n");
    pre_reqs.extend_from_slice(b"\xff\xff\n");
    pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{}}\n");
    pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"../evil\"}}\n");
    pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/create\",\"params\":{\"session_id\":\"rpc-s1\",\"goal\":\"check rpc\"}}\n");
    pre_reqs.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-s1\",\"prompt\":\"ping\",\"provider\":\"openai\"}}\n");
    cli_w.write_all(&pre_reqs).await.unwrap();

    let mut responses = Vec::new();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").is_some() {
            let done = v.get("id") == Some(&json!(4));
            responses.push(v);
            if done {
                break;
            }
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"task/state\",\"params\":{\"session_id\":\"rpc-s1\"}}\n").await.unwrap();
    let r5: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    responses.push(r5);

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let r6: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    responses.push(r6);
    srv_handle.await.unwrap().unwrap();

    assert_eq!(responses.len(), 7);
    assert_eq!(responses[0]["result"]["protocol"], "ndjson-rpc-2.0");
    assert_eq!(responses[1]["error"]["code"], -32700);
    assert_eq!(responses[2]["error"]["code"], -32602);
    assert_eq!(responses[3]["result"]["session_id"], "rpc-s1");
    assert_eq!(responses[4]["result"]["final_text"], json!("RPC OK"));
    assert!(responses[5]["result"]["handoff_capsule"]
        .as_str()
        .unwrap()
        .contains("check rpc"));
    assert_eq!(responses[6]["result"]["ok"], json!(true));
}

fn setup_rpc_test_env(
    base_url: String,
    wire_kind: WireKind,
) -> (tempfile::TempDir, AppPaths, Arc<AccountPool>, Arc<WireClient>) {
    let dir = tempdir().unwrap();
    let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
    let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
    let oai = specs.get_mut("openai").unwrap();
    oai.wire = wire_kind;
    oai.base_url = base_url;

    let vault = CredentialVault::new(&paths.vault_dir);
    vault
        .upsert_account(AccountRecord {
            id: "oai-1".into(),
            provider: "openai".into(),
            label: "test".into(),
            method: AuthMethod::ApiKey,
            token: Some(TokenSet {
                access_token: "sk-oai-test".into(),
                refresh_token: None,
                expires_at_epoch_s: None,
                token_type: None,
                scope: None,
            }),
            external_cmd: None,
            model_override: None,
            oauth_client_id: None,
        })
        .unwrap();

    let http = reqwest::Client::new();
    let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
    let wire = Arc::new(WireClient::new(http, pool.clone()));
    (dir, paths, pool, wire)
}

async fn read_http_body(sock: &mut tokio::net::TcpStream) -> String {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut expected_len = None;
    let mut header_end = None;
    loop {
        let n = sock.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let hdrs = String::from_utf8_lossy(&raw[..pos + 4]);
                for line in hdrs.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            expected_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
            }
        }
        if let (Some(he), Some(len)) = (header_end, expected_len) {
            if raw.len() >= he + len {
                return String::from_utf8_lossy(&raw[he..he + len]).into_owned();
            }
        }
    }
    String::new()
}

#[tokio::test]
async fn rpc_contract_propagates_system_prompt_effort_tool_args_and_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let cap_srv = captured.clone();

    tokio::spawn(async move {
        for step in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            cap_srv.lock().unwrap().push(parsed);
            let sse = if step == 0 {
                concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"patch\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"hi\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":120,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":60}}}}\n\n"
                )
            } else {
                concat!(
                    "event: response.output_text.delta\ndata: {\"delta\":\"Wrote note\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":160,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":100}}}}\n\n"
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);

    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });

    let mut lines = tokio::io::BufReader::new(cli_r).lines();
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["result"]["capabilities"]["system_prompt"], json!(true));
    assert_eq!(init["result"]["capabilities"]["turn_cancel"], json!(true));
    assert_eq!(init["result"]["capabilities"]["interactive_approval"], json!(true));
    assert_eq!(init["result"]["capabilities"]["external_mcp"], json!(false));

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-contract\",\"system_prompt\":\"CUSTOM_PERSONA_TOKEN\",\"sandbox_policy\":\"workspace_write\"}}\n").await.unwrap();
    let created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(created["result"]["session_id"], "s-contract");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-contract\",\"prompt\":\"do it\",\"provider\":\"openai\",\"effort\":\"high\",\"max_tokens\":2048}}\n").await.unwrap();
    let mut saw_tool_args = false;
    let mut saw_usage_update = false;
    let mut turn_resp = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("tool/start") {
            assert_eq!(v["params"]["session_id"], "s-contract");
            assert_eq!(v["params"]["arguments"]["path"], "note.txt");
            saw_tool_args = true;
        }
        if v.get("method").and_then(Value::as_str) == Some("usage/update") {
            assert_eq!(v["params"]["session_id"], "s-contract");
            assert!(v["params"]["context_tokens"].as_u64().unwrap_or(0) > 0);
            saw_usage_update = true;
        }
        if v.get("id") == Some(&json!(3)) {
            turn_resp = Some(v);
            break;
        }
    }
    assert!(saw_tool_args);
    assert!(saw_usage_update);
    let resp3 = turn_resp.unwrap();
    assert_eq!(resp3["result"]["final_text"], "Wrote note");
    assert_eq!(resp3["result"]["usage"]["output_tokens"], json!(30));

    {
        let reqs = captured.lock().unwrap();
        assert!(reqs[0]["instructions"].as_str().unwrap().contains("CUSTOM_PERSONA_TOKEN"));
        assert_eq!(reqs[0]["reasoning"]["effort"], "high");
        assert_eq!(reqs[0]["max_output_tokens"], json!(2048));
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_turn_cancel_unblocks_and_recovers_cleanly_across_restart() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = calls.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let c = calls_srv.fetch_add(1, Ordering::SeqCst);
            let _body = read_http_body(&mut sock).await;
            if c == 0 {
                let sse = "event: response.output_text.delta\ndata: {\"delta\":\"partial\"}\n\n";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(header.as_bytes()).await;
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            } else {
                let sse = concat!(
                    "event: response.output_text.delta\ndata: {\"delta\":\"RESUMED_OK\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":40,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":20}}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let (paths_c, pool_c, wire_c, ws_c) = (paths.clone(), pool.clone(), wire.clone(), ws.clone());
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-cancel\",\"prompt\":\"hang\",\"provider\":\"openai\"}}\n").await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("turn/delta") {
                break;
            }
        }

        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
        let mut saw_cancel_ok = false;
        let mut saw_turn_cancelled = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(3)) {
                assert_eq!(v["result"]["cancelled"], json!(true));
                saw_cancel_ok = true;
            }
            if v.get("id") == Some(&json!(2)) {
                assert_eq!(v["error"]["code"], json!(-32004));
                saw_turn_cancelled = true;
            }
            if saw_cancel_ok && saw_turn_cancelled {
                break;
            }
        }
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let _ = lines.next_line().await.unwrap().unwrap();
        srv_handle.await.unwrap().unwrap();
    }

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle2 = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"task/state\",\"params\":{\"session_id\":\"s-cancel\"}}\n").await.unwrap();
    let st: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(st["result"]["state"]["task_id"], "s-cancel");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-cancel\",\"prompt\":\"continue\",\"provider\":\"openai\"}}\n").await.unwrap();
    let mut resumed_ok = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(11)) {
            assert_eq!(v["result"]["final_text"], "RESUMED_OK");
            resumed_ok = true;
            break;
        }
    }
    assert!(resumed_ok);
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle2.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_turns_and_restarts_do_not_replay_stale_shell_results() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let step_num = Arc::new(AtomicUsize::new(0));
    let step_srv = step_num.clone();

    tokio::spawn(async move {
        for _ in 0..4 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let n = step_srv.fetch_add(1, Ordering::SeqCst);
            let sse = match n {
                0 => concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"sh\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"cmd\\\":\\\"cat counter.txt\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                ).to_string(),
                1 => {
                    let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().trim().to_string();
                    format!(
                        "event: response.output_text.delta\ndata: {{\"delta\":\"T1:{out}\"}}\n\nevent: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                    )
                }
                2 => concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"sh\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_2\",\"delta\":\"{\\\"cmd\\\":\\\"cat counter.txt\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_2\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                ).to_string(),
                _ => {
                    let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().trim().to_string();
                    format!(
                        "event: response.output_text.delta\ndata: {{\"delta\":\"T2:{out}\"}}\n\nevent: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                    )
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("counter.txt"), "v1\n").unwrap();

    for (turn_idx, expected) in [(1, "T1:v1"), (2, "T2:v2")] {
        if turn_idx == 2 {
            std::fs::write(ws.join("counter.txt"), "v2\n").unwrap();
        }
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let (paths_c, pool_c, wire_c, ws_c) =
            (paths.clone(), pool.clone(), wire.clone(), ws.clone());
        let srv_handle = tokio::spawn(async move {
            rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
        });
        let mut lines = tokio::io::BufReader::new(cli_r).lines();

        let reqs = format!(
            "{}\n{}\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"session/create","params":{"session_id":"s-stale"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"turn/run","params":{"session_id":"s-stale","prompt":"read","provider":"openai"}}"#,
        );
        cli_w.write_all(reqs.as_bytes()).await.unwrap();
        while let Some(line) = lines.next_line().await.unwrap() {
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id") == Some(&json!(2)) {
                assert_eq!(v["result"]["final_text"], expected);
                break;
            }
        }
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
        let shut: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(shut["result"]["ok"], json!(true));
        srv_handle.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn rpc_interactive_approval_and_readonly_policy_enforce_decisions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let step_num = Arc::new(AtomicUsize::new(0));
    let step_srv = step_num.clone();

    tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let n = step_srv.fetch_add(1, Ordering::SeqCst);
            let sse = match n {
                0 => concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"patch\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_1\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"blocked.txt\\\",\\\"content\\\":\\\"nope\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_1\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                ).to_string(),
                1 => {
                    let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().to_string();
                    assert!(out.contains("approval denied"));
                    concat!(
                        "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"patch\"}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_2\",\"delta\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"allowed.txt\\\",\\\"content\\\":\\\"yes\\\"}\"}\n\n",
                        "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_2\"}\n\n",
                        "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                    ).to_string()
                }
                _ => {
                    let out = parsed["input"].as_array().unwrap().last().unwrap()["output"].as_str().unwrap().to_string();
                    assert!(out.contains("wrote allowed.txt"));
                    "event: response.output_text.delta\ndata: {\"delta\":\"APPROVAL_FLOW_OK\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n".to_string()
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let (paths_c, pool_c, wire_c, ws_c) = (paths.clone(), pool.clone(), wire.clone(), ws.clone());
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths_c, pool_c, wire_c, ws_c, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-ap\",\"require_approval\":true}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-ap\",\"prompt\":\"write\",\"provider\":\"openai\"}}\n").await.unwrap();
    let mut approval_count = 0usize;
    let mut turn_final = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("approval/request") {
            approval_count += 1;
            let aid = v["params"]["approval_id"].as_str().unwrap();
            let allow = approval_count == 2;
            let reply = json!({
                "jsonrpc": "2.0",
                "id": 100 + approval_count,
                "method": "approval/respond",
                "params": { "approval_id": aid, "allow": allow, "reason": if allow { Value::Null } else { json!("no") } }
            });
            let mut msg = reply.to_string();
            msg.push('\n');
            cli_w.write_all(msg.as_bytes()).await.unwrap();
        }
        if v.get("id") == Some(&json!(2)) {
            turn_final = Some(v["result"]["final_text"].as_str().unwrap().to_string());
            break;
        }
    }
    assert_eq!(approval_count, 2);
    assert_eq!(turn_final.as_deref(), Some("APPROVAL_FLOW_OK"));
    assert!(!ws.join("blocked.txt").exists());
    assert_eq!(std::fs::read_to_string(ws.join("allowed.txt")).unwrap(), "yes");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-ro\",\"sandbox_policy\":\"read_only\"}}\n").await.unwrap();
    let ro_created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ro_created["result"]["sandbox_policy"], "read_only");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn rpc_turn_cancel_during_running_shell_kills_grandchild_and_prevents_marker() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let step_num = Arc::new(AtomicUsize::new(0));
    let step_srv = step_num.clone();

    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            let n = step_srv.fetch_add(1, Ordering::SeqCst);
            let sse = match n {
                0 => concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_hang\",\"type\":\"function_call\",\"call_id\":\"c_hang\",\"name\":\"sh\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_hang\",\"delta\":\"{\\\"cmd\\\":\\\"(echo started > rpc_ready.txt; sleep 0.6; echo leaked > rpc_marker.txt) & wait\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_hang\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                ),
                _ => {
                    let input = parsed["input"].as_array().unwrap();
                    assert!(input.iter().any(|item| item["type"] == "function_call" && item["call_id"] == "c_hang"));
                    assert!(input.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == "c_hang"));
                    "event: response.output_text.delta\ndata: {\"delta\":\"RECOVERED_AFTER_SHELL_CANCEL\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let ws_c = ws.clone();
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws_c, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-sh-cancel\"}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-sh-cancel\",\"prompt\":\"run long\",\"provider\":\"openai\"}}\n").await.unwrap();
    let ready = ws.join("rpc_ready.txt");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !ready.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(ready.exists(), "rpc shell grandchild did not signal readiness");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-sh-cancel\"}}\n").await.unwrap();
    let mut saw_cancel_ok = false;
    let mut saw_turn_cancelled = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(3)) {
            assert_eq!(v["result"]["cancelled"], json!(true));
            assert_eq!(v["result"]["termination_confirmed"], json!(true));
            assert_eq!(
                v["result"]["termination_scope"],
                json!("direct_child_and_pinned_pgid")
            );
            assert_eq!(v["result"]["full_tree_verified"], json!(false));
            saw_cancel_ok = true;
        }
        if v.get("id") == Some(&json!(2)) {
            assert_eq!(v["error"]["code"], json!(-32004), "unexpected turn error: {v}");
            saw_turn_cancelled = true;
        }
        if saw_cancel_ok && saw_turn_cancelled {
            break;
        }
    }
    assert!(saw_cancel_ok && saw_turn_cancelled);

    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(!ws.join("rpc_marker.txt").exists(), "cancelled rpc shell grandchild wrote marker");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-sh-cancel\",\"prompt\":\"resume\",\"provider\":\"openai\"}}\n").await.unwrap();
    let mut recovered = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(4)) {
            assert_eq!(v["result"]["final_text"], "RECOVERED_AFTER_SHELL_CANCEL");
            recovered = true;
            break;
        }
    }
    assert!(recovered);

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[test]
fn rpc_unconfirmed_cancel_maps_to_error_32005() {
    let msg = format!("{}process group still alive", aether_agent::TURN_CANCEL_UNCONFIRMED_PREFIX);
    assert_eq!(rpc::outcome_error_code(&msg), -32005);
    assert_eq!(rpc::outcome_error_code(aether_agent::TURN_CANCELLED_ERR), -32004);
    assert_eq!(rpc::outcome_error_code("other failure"), -32002);
}

async fn read_http_req_headers_and_body(sock: &mut tokio::net::TcpStream) -> (String, String) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut expected_len = None;
    let mut header_end = None;
    loop {
        let n = sock.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let hdrs = String::from_utf8_lossy(&raw[..pos + 4]);
                for line in hdrs.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            expected_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
            }
        }
        if let (Some(he), Some(len)) = (header_end, expected_len) {
            if raw.len() >= he + len {
                let hdrs = String::from_utf8_lossy(&raw[..he]).into_owned();
                let body = String::from_utf8_lossy(&raw[he..he + len]).into_owned();
                return (hdrs, body);
            }
        }
    }
    (String::new(), String::new())
}

#[tokio::test]
async fn rpc_turn_steer_injects_between_steps_without_cancelling_and_preserves_order() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let cap_srv = captured.clone();

    tokio::spawn(async move {
        for step in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            cap_srv.lock().unwrap().push(parsed);
            let sse = if step == 0 {
                concat!(
                    "event: response.output_item.added\ndata: {\"item\":{\"id\":\"fc_s1\",\"type\":\"function_call\",\"call_id\":\"c_s1\",\"name\":\"sh\"}}\n\n",
                    "event: response.function_call_arguments.delta\ndata: {\"item_id\":\"fc_s1\",\"delta\":\"{\\\"cmd\\\":\\\"sleep 0.25 && echo TOOL_DONE\\\"}\"}\n\n",
                    "event: response.function_call_arguments.done\ndata: {\"item_id\":\"fc_s1\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                )
            } else {
                concat!(
                    "event: response.output_text.delta\ndata: {\"delta\":\"STEERED_FINAL\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n").await.unwrap();
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["result"]["capabilities"]["turn_steer"], json!(true));
    assert_eq!(init["result"]["capabilities"]["auto_compaction"], json!(true));

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-steer\"}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-steer\",\"prompt\":\"run sleep\",\"provider\":\"openai\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("tool/start") {
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-steer\",\"text\":\"first steer note\"}}\n").await.unwrap();
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-steer\",\"text\":\"second steer note\"}}\n").await.unwrap();

    let mut steer_acks = 0usize;
    let mut saw_steered_notif = false;
    let mut saw_tool_ok = false;
    let mut final_text = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(4)) || v.get("id") == Some(&json!(5)) {
            assert_eq!(v["result"]["queued"], json!(true));
            steer_acks += 1;
        }
        if v.get("method").and_then(Value::as_str) == Some("tool/end") {
            assert_eq!(v["params"]["is_error"], json!(false));
            assert!(v["params"]["output"].as_str().unwrap().contains("TOOL_DONE"));
            saw_tool_ok = true;
        }
        if v.get("method").and_then(Value::as_str) == Some("turn/steered") {
            assert_eq!(v["params"]["count"], json!(2));
            assert!(v["params"]["text"].as_str().unwrap().contains("first steer note\nsecond steer note"));
            saw_steered_notif = true;
        }
        if v.get("id") == Some(&json!(3)) {
            final_text = Some(v["result"]["final_text"].as_str().unwrap().to_string());
            break;
        }
    }
    assert_eq!(steer_acks, 2);
    assert!(saw_tool_ok);
    assert!(saw_steered_notif);
    assert_eq!(final_text.as_deref(), Some("STEERED_FINAL"));

    {
        let reqs = captured.lock().unwrap();
        let input2 = reqs[1]["input"].to_string();
        let p1 = input2.find("first steer note").expect("missing first steer");
        let p2 = input2.find("second steer note").expect("missing second steer");
        assert!(p1 < p2, "steer order not preserved");
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_turn_steer_during_final_stream_continues_and_cancel_recovers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let step_num = Arc::new(AtomicUsize::new(0));
    let step_srv = step_num.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let _ = read_http_body(&mut sock).await;
            let n = step_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let s1 = "event: response.output_text.delta\ndata: {\"delta\":\"part1\"}\n\n";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    s1.len(),
                    s1
                );
                let _ = sock.write_all(header.as_bytes()).await;
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                let s2 = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":4,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
                let chunk2 = format!("{:x}\r\n{}\r\n0\r\n\r\n", s2.len(), s2);
                let _ = sock.write_all(chunk2.as_bytes()).await;
            } else if n == 1 {
                let sse = "event: response.output_text.delta\ndata: {\"delta\":\"hang2\"}\n\n";
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(header.as_bytes()).await;
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            } else {
                let sse = concat!(
                    "event: response.output_text.delta\ndata: {\"delta\":\"AFTER_STEER_CANCEL\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-st-cancel\"}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-st-cancel\",\"prompt\":\"start\",\"provider\":\"openai\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("turn/delta") {
            break;
        }
    }
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/steer\",\"params\":{\"session_id\":\"s-st-cancel\",\"text\":\"redirect step\"}}\n").await.unwrap();
    let mut saw_step2 = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("turn/delta")
            && v["params"]["delta"] == "hang2"
        {
            saw_step2 = true;
            break;
        }
    }
    assert!(saw_step2);

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/cancel\",\"params\":{\"session_id\":\"s-st-cancel\"}}\n").await.unwrap();
    let mut cancel_done = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(2)) {
            assert_eq!(v["error"]["code"], json!(-32004));
            cancel_done = true;
        }
        if cancel_done && v.get("id") == Some(&json!(4)) {
            assert_eq!(v["result"]["cancelled"], json!(true));
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-st-cancel\",\"prompt\":\"finish\",\"provider\":\"openai\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(5)) {
            assert_eq!(v["result"]["final_text"], "AFTER_STEER_CANCEL");
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_auto_compaction_triggers_and_preserves_tool_pairs_and_task_state() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let cap_srv = captured.clone();

    tokio::spawn(async move {
        for step in 0..7 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let body = read_http_body(&mut sock).await;
            let parsed: Value = serde_json::from_str(&body).unwrap();
            cap_srv.lock().unwrap().push(parsed);
            let sse = if step < 6 {
                let big_cmd = format!("echo STEP_{step}_{}", "PADDING_DATA_".repeat(12));
                format!(
                    concat!(
                        "event: response.output_item.added\ndata: {{\"item\":{{\"id\":\"fc_{0}\",\"type\":\"function_call\",\"call_id\":\"c_{0}\",\"name\":\"sh\"}}}}\n\n",
                        "event: response.function_call_arguments.delta\ndata: {{\"item_id\":\"fc_{0}\",\"delta\":\"{{\\\"cmd\\\":\\\"{1}\\\"}}\"}}\n\n",
                        "event: response.function_call_arguments.done\ndata: {{\"item_id\":\"fc_{0}\"}}\n\n",
                        "event: response.completed\ndata: {{\"response\":{{\"usage\":{{\"input_tokens\":40,\"output_tokens\":10,\"input_tokens_details\":{{\"cached_tokens\":0}}}}}}}}\n\n"
                    ),
                    step, big_cmd
                )
            } else {
                concat!(
                    "event: response.output_text.delta\ndata: {\"delta\":\"COMPACTION_OK\"}\n\n",
                    "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n"
                )
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiResponses);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/create\",\"params\":{\"session_id\":\"s-compact\",\"goal\":\"preserve compaction goal\"}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-compact\",\"prompt\":\"run multiple steps\",\"provider\":\"openai\",\"compaction_threshold_tokens\":350}}\n").await.unwrap();
    let mut saw_compacted = false;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method").and_then(Value::as_str) == Some("context/compacted") {
            assert!(
                v["params"]["after_tokens"].as_u64().unwrap()
                    < v["params"]["before_tokens"].as_u64().unwrap()
            );
            saw_compacted = true;
        }
        if v.get("id") == Some(&json!(2)) {
            assert_eq!(v["result"]["final_text"], "COMPACTION_OK");
            break;
        }
    }
    assert!(saw_compacted, "expected context/compacted notification");

    {
        let reqs = captured.lock().unwrap();
        let last_input = reqs.last().unwrap()["input"].to_string();
        assert!(last_input.contains("[COMPACTED_CONTEXT]"));
        assert!(last_input.contains("preserve compaction goal"));
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_media_attachment_and_auth_management_never_leak_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_hdrs = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_body = Arc::new(std::sync::Mutex::new(String::new()));
    let h_srv = seen_hdrs.clone();
    let b_srv = seen_body.clone();

    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (hdrs, body) = read_http_req_headers_and_body(&mut sock).await;
        *h_srv.lock().unwrap() = hdrs;
        *b_srv.lock().unwrap() = body;
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"GOOGLE_MEDIA_OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5,\"cachedContentTokenCount\":0}}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    });

    let dir = tempdir().unwrap();
    let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
    let mut specs = ProviderAuthSpec::builtin_registry();
    specs.get_mut("google").unwrap().base_url = format!("http://{addr}/v1beta");
    let vault = CredentialVault::new(&paths.vault_dir);
    let http = reqwest::Client::new();
    let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
    let wire = Arc::new(WireClient::new(http, pool.clone()));
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth/providers\",\"params\":{}}\n").await.unwrap();
    let prov_line = lines.next_line().await.unwrap().unwrap();
    let prov: Value = serde_json::from_str(&prov_line).unwrap();
    assert!(prov["result"].as_array().unwrap().iter().any(|p| p["id"] == "google"));

    let secret = "SECRET_GEMINI_KEY_XYZ";
    let add_req = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"auth/add_key\",\"params\":{{\"provider\":\"google\",\"api_key\":\"{secret}\",\"label\":\"g-main\"}}}}\n"
    );
    cli_w.write_all(add_req.as_bytes()).await.unwrap();
    let add_line = lines.next_line().await.unwrap().unwrap();
    assert!(!add_line.contains(secret), "secret leaked in add_key response");
    let add_resp: Value = serde_json::from_str(&add_line).unwrap();
    let acct_id = add_resp["result"]["id"].as_str().unwrap().to_string();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"auth/status\",\"params\":{}}\n").await.unwrap();
    let st_line = lines.next_line().await.unwrap().unwrap();
    assert!(!st_line.contains(secret), "secret leaked in auth/status");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-media\",\"prompt\":\"bad\",\"provider\":\"google\",\"media\":[{\"mime_type\":\"image/svg+xml\",\"data_base64\":\"AAAA\"}]}}\n").await.unwrap();
    let bad_media: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(bad_media["error"]["code"], json!(-32602));

    let b64_png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nFAKEPNG");
    let media_req = json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "turn/run",
        "params": {
            "session_id": "s-media",
            "prompt": "inspect png",
            "provider": "google",
            "media": [{ "mime_type": "image/png", "data_base64": b64_png }]
        }
    });
    let mut media_line = media_req.to_string();
    media_line.push('\n');
    cli_w.write_all(media_line.as_bytes()).await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(5)) {
            assert_eq!(v["result"]["final_text"], "GOOGLE_MEDIA_OK");
            break;
        }
    }
    assert!(seen_hdrs.lock().unwrap().to_ascii_lowercase().contains(&format!("x-goog-api-key: {}", secret.to_ascii_lowercase())));
    assert!(seen_body.lock().unwrap().contains("\"mimeType\":\"image/png\""));

    let rm_req = format!("{{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"auth/remove\",\"params\":{{\"id\":\"{acct_id}\"}}}}\n");
    cli_w.write_all(rm_req.as_bytes()).await.unwrap();
    let rm_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(rm_resp["result"]["removed"], json!(true));

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_billing_mode_isolates_subscription_from_metered_api_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_srv = seen_auth.clone();

    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let (hdrs, _body) = read_http_req_headers_and_body(&mut sock).await;
            let auth_line = hdrs
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or_default()
                .to_string();
            seen_srv.lock().unwrap().push(auth_line);
            let sse = "event: response.output_text.delta\ndata: {\"delta\":\"BILLING_OK\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let dir = tempdir().unwrap();
    let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
    let mut specs = ProviderAuthSpec::builtin_registry();
    specs.get_mut("openai").unwrap().base_url = format!("http://{addr}/v1");
    let vault = CredentialVault::new(&paths.vault_dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    vault
        .upsert_account(AccountRecord {
            id: "openai-sub".into(),
            provider: "openai".into(),
            label: "chatgpt-sub".into(),
            method: AuthMethod::OAuthPkce,
            token: Some(TokenSet {
                access_token: "SUB_TOKEN_ONLY".into(),
                refresh_token: Some("SUB_REFRESH".into()),
                expires_at_epoch_s: Some(now + 3600),
                token_type: Some("Bearer".into()),
                scope: None,
            }),
            external_cmd: None,
            model_override: None,
            oauth_client_id: Some("dynamic_agent_client".into()),
        })
        .unwrap();
    vault
        .upsert_account(AccountRecord {
            id: "openai-key".into(),
            provider: "openai".into(),
            label: "metered-key".into(),
            method: AuthMethod::ApiKey,
            token: Some(TokenSet {
                access_token: "METERED_KEY_ONLY".into(),
                refresh_token: None,
                expires_at_epoch_s: None,
                token_type: Some("Bearer".into()),
                scope: None,
            }),
            external_cmd: None,
            model_override: None,
            oauth_client_id: None,
        })
        .unwrap();
    let http = reqwest::Client::new();
    let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
    let wire = Arc::new(WireClient::new(http, pool.clone()));
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams(srv_r, srv_w, paths, pool, wire, ws, SandboxConfig::None, false).await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"auth/status\",\"params\":{}}\n").await.unwrap();
    let st_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let arr = st_resp["result"].as_array().unwrap();
    assert!(arr.iter().any(|a| a["id"] == "openai-sub" && a["billing_class"] == "subscription"));
    assert!(arr.iter().any(|a| a["id"] == "openai-key" && a["billing_class"] == "metered"));

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"ambiguous\",\"provider\":\"openai\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(2)) {
            let err_msg = v["error"]["message"].as_str().unwrap_or("");
            assert!(err_msg.contains("mixes subscription") || err_msg.contains("billing_mode"), "expected mixed pool rejection: {v}");
            break;
        }
    }
    assert!(seen_auth.lock().unwrap().is_empty(), "ambiguous mixed pool must not issue any upstream HTTP call");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"sub only\",\"provider\":\"openai\",\"billing_mode\":\"subscription\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(3)) {
            assert_eq!(v["result"]["final_text"], "BILLING_OK");
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"metered only\",\"provider\":\"openai\",\"billing_mode\":\"metered\"}}\n").await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(4)) {
            assert_eq!(v["result"]["final_text"], "BILLING_OK");
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"s-bill\",\"prompt\":\"bad mode\",\"provider\":\"openai\",\"billing_mode\":\"invalid\"}}\n").await.unwrap();
    let bad_resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(bad_resp["error"]["code"], json!(-32602));

    let recorded = seen_auth.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[0].contains("SUB_TOKEN_ONLY"), "{recorded:?}");
    assert!(recorded[1].contains("METERED_KEY_ONLY"), "{recorded:?}");

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();
    srv_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_configurable_limits_omit_forward_reject_invalid_and_enforce_line_cap() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let captured_srv = captured_bodies.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            if let Ok(v) = serde_json::from_str(&read_http_body(&mut sock).await) {
                captured_srv.lock().unwrap().push(v);
            }
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let dir = tempdir().unwrap();
    let paths = AppPaths::from_roots(dir.path().join("cfg"), dir.path().join("data"));
    let mut specs: HashMap<String, ProviderAuthSpec> = ProviderAuthSpec::builtin_registry();
    let oai = specs.get_mut("openai").unwrap();
    oai.wire = WireKind::OpenAiChat;
    oai.base_url = format!("http://{addr}/v1");

    let vault = CredentialVault::new(&paths.vault_dir);
    vault
        .upsert_account(AccountRecord {
            id: "oai-1".into(),
            provider: "openai".into(),
            label: "test".into(),
            method: AuthMethod::ApiKey,
            token: Some(TokenSet {
                access_token: "sk-oai-test".into(),
                refresh_token: None,
                expires_at_epoch_s: None,
                token_type: None,
                scope: None,
            }),
            external_cmd: None,
            model_override: None,
            oauth_client_id: None,
        })
        .unwrap();

    let http = reqwest::Client::new();
    let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
    let wire = Arc::new(WireClient::new(http, pool.clone()));

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let (cli_r, mut cli_w) = tokio::io::split(client_io);
    let srv_paths = paths.clone();
    let srv_pool = pool.clone();
    let srv_wire = wire.clone();
    let srv_ws = dir.path().to_path_buf();
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams_with_limits(
            srv_r,
            srv_w,
            srv_paths,
            srv_pool,
            srv_wire,
            srv_ws,
            SandboxConfig::None,
            false,
            rpc::RpcLimits {
                default_max_turns: None,
                default_max_tokens: None,
                default_shell_timeout_s: None,
                max_rpc_line_bytes: Some(256),
                effort_mode: EffortMode::Fixed,
                cleanup_on_eof: false,
            },
        )
        .await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    let mut resps = Vec::new();
    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    resps.push(serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap()).unwrap());

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"unbounded\",\"provider\":\"openai\",\"max_turns\":\"unlimited\",\"max_tokens\":0,\"shell_timeout_s\":null}}\n")
        .await
        .unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(2)) {
            resps.push(v);
            break;
        }
    }

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"big\",\"provider\":\"openai\",\"max_tokens\":250000}}\n")
        .await
        .unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(3)) {
            resps.push(v);
            break;
        }
    }

    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad1\",\"max_tokens\":-1}}\n").await.unwrap();
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad2\",\"max_turns\":\"bad\"}}\n").await.unwrap();
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"turn/run\",\"params\":{\"session_id\":\"rpc-lim\",\"prompt\":\"bad3\",\"shell_timeout_s\":true}}\n").await.unwrap();
    cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"shutdown\",\"params\":{}}\n").await.unwrap();
    while resps.len() < 7 {
        let line = lines.next_line().await.unwrap().unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").is_some() {
            resps.push(v);
        }
    }
    srv_handle.await.unwrap().unwrap();

    assert_eq!(resps.len(), 7);
    assert_eq!(resps[0]["result"]["capabilities"]["configurable_limits"], json!(true));
    assert_eq!(resps[1]["result"]["final_text"], json!("OK"));
    assert_eq!(resps[2]["result"]["final_text"], json!("OK"));
    assert_eq!(resps[3]["error"]["code"], -32602);
    assert_eq!(resps[4]["error"]["code"], -32602);
    assert_eq!(resps[5]["error"]["code"], -32602);

    {
        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].get("max_tokens").is_none());
        assert_eq!(bodies[1]["max_tokens"], json!(250_000));
    }

    let big_line = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"turn/run\",\"params\":{{\"session_id\":\"rpc-lim\",\"prompt\":\"{}\",\"provider\":\"openai\"}}}}\n",
        "x".repeat(400)
    );
    let mut out_bounded = Vec::new();
    rpc::serve_streams_with_limits(
        big_line.as_bytes(),
        &mut out_bounded,
        paths.clone(),
        pool.clone(),
        wire.clone(),
        dir.path().to_path_buf(),
        SandboxConfig::None,
        false,
        rpc::RpcLimits {
            max_rpc_line_bytes: Some(256),
            ..rpc::RpcLimits::default()
        },
    )
    .await
    .unwrap();
    let err_line: Value =
        serde_json::from_str(String::from_utf8(out_bounded).unwrap().trim()).unwrap();
    assert_eq!(err_line["error"]["code"], -32600);

    let (client_unb, server_unb) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_unb);
    let (cli_r, mut cli_w) = tokio::io::split(client_unb);
    let srv_ws = dir.path().to_path_buf();
    let unb_handle = tokio::spawn(async move {
        rpc::serve_streams_with_limits(
            srv_r,
            srv_w,
            paths,
            pool,
            wire,
            srv_ws,
            SandboxConfig::None,
            false,
            rpc::RpcLimits {
                max_rpc_line_bytes: None,
                ..rpc::RpcLimits::default()
            },
        )
        .await
    });
    let mut unb_lines = tokio::io::BufReader::new(cli_r).lines();
    cli_w.write_all(big_line.as_bytes()).await.unwrap();
    let mut ok_99 = None;
    while let Some(line) = unb_lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(99)) {
            ok_99 = Some(v);
            break;
        }
    }
    assert_eq!(ok_99.unwrap()["result"]["final_text"], json!("OK"));
    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":100,\"method\":\"shutdown\",\"params\":{}}\n")
        .await
        .unwrap();
    let _ = unb_lines.next_line().await.unwrap().unwrap();
    unb_handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn rpc_cleanup_on_eof_archives_sessions_and_emits_turn_outcome_and_metrics() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = read_http_body(&mut sock).await;
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"DONE\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":4}}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let (dir, paths, pool, wire) =
        setup_rpc_test_env(format!("http://{addr}/v1"), WireKind::OpenAiChat);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let srv_paths = paths.clone();
    let srv_ws = dir.path().to_path_buf();
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams_with_limits(
            srv_r,
            srv_w,
            srv_paths,
            pool,
            wire,
            srv_ws,
            SandboxConfig::None,
            false,
            rpc::RpcLimits {
                cleanup_on_eof: true,
                ..rpc::RpcLimits::default()
            },
        )
        .await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    let init: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(init["result"]["capabilities"]["turn_outcome"], json!(true));
    assert_eq!(init["result"]["capabilities"]["cleanup_on_eof"], json!(true));
    assert_eq!(init["result"]["capabilities"]["kv_cache_monitor"], json!(true));

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"eof-s1\"}}\n")
        .await
        .unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"server/metrics\",\"params\":{}}\n")
        .await
        .unwrap();
    let metrics: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(metrics["result"]["sessions"], json!(1));
    assert!(metrics["result"]["live_rss_bytes"].as_u64().unwrap_or(0) > 0);

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"turn/run\",\"params\":{\"session_id\":\"eof-s1\",\"prompt\":\"hi\",\"provider\":\"openai\"}}\n")
        .await
        .unwrap();
    let mut saw_outcome = None;
    let mut resp_4 = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("method") == Some(&json!("turn/outcome")) {
            saw_outcome = Some(v);
        } else if v.get("id") == Some(&json!(4)) {
            resp_4 = Some(v);
            break;
        }
    }
    let outcome = saw_outcome.expect("turn/outcome notification must be emitted");
    assert_eq!(outcome["params"]["success"], json!(true));
    assert_eq!(outcome["params"]["stop_reason"], json!("completed"));
    let r4 = resp_4.unwrap();
    assert_eq!(r4["result"]["success"], json!(true));
    assert_eq!(r4["result"]["stop_reason"], json!("completed"));

    assert!(paths.sessions_dir.join("eof-s1.jsonl").exists());
    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(lines);
    srv_handle.await.unwrap().unwrap();
    srv.abort();

    assert!(!paths.sessions_dir.join("eof-s1.jsonl").exists());
    assert!(paths.sessions_dir.join("archived").join("eof-s1.jsonl").exists());
}

#[tokio::test]
async fn rpc_cleanup_on_eof_archives_zero_turn_session_task_state() {
    let (dir, paths, pool, wire) =
        setup_rpc_test_env("http://127.0.0.1:1/v1".into(), WireKind::OpenAiChat);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server);
    let (cli_r, mut cli_w) = tokio::io::split(client);
    let srv_paths = paths.clone();
    let srv_ws = dir.path().to_path_buf();
    let srv_handle = tokio::spawn(async move {
        rpc::serve_streams_with_limits(
            srv_r,
            srv_w,
            srv_paths,
            pool,
            wire,
            srv_ws,
            SandboxConfig::None,
            false,
            rpc::RpcLimits {
                cleanup_on_eof: true,
                ..rpc::RpcLimits::default()
            },
        )
        .await
    });
    let mut lines = tokio::io::BufReader::new(cli_r).lines();

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
        .await
        .unwrap();
    let _ = lines.next_line().await.unwrap().unwrap();

    cli_w
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/create\",\"params\":{\"session_id\":\"zero-turn-1\"}}\n")
        .await
        .unwrap();
    let created: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(created["result"]["session_id"], json!("zero-turn-1"));

    assert!(
        paths.state_dir.join("zero-turn-1.task.json").exists(),
        "session/create must persist the initial TaskState to disk even with zero turns"
    );

    cli_w.shutdown().await.unwrap();
    drop(cli_w);
    drop(lines);
    srv_handle.await.unwrap().unwrap();

    assert!(!paths.state_dir.join("zero-turn-1.task.json").exists());
    assert!(paths
        .state_dir
        .join("archived")
        .join("zero-turn-1.task.json")
        .exists());
}
