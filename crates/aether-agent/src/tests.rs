use crate::{AgentConfig, AgentEvent, AgentLoop, EffortMode};
use aether_auth::{
    AccountPool, AccountRecord, AuthMethod, BillingPolicy, CredentialVault, ProviderAuthSpec,
    TokenSet, WireKind,
};
use aether_core::{
    AttemptIdentity, BlobStore, CompactionPolicy, SessionTree, TaskState, ToolReceiptLedger,
};
use aether_exec::{ExecContext, HookRunner, SandboxConfig, SandboxPolicy};
use aether_wire::WireClient;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

#[tokio::test]
async fn end_to_end_agent_loop_runs_anthropic_tools_checkpoint_and_rewind() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let turn_num = Arc::new(AtomicUsize::new(0));
    let turn_srv = turn_num.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = turn_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;

            let sse = match n {
                0 => concat!(
                    "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":50}}}\n\n",
                    "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_cp\",\"name\":\"ctx\"}}\n\n",
                    "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"op\\\":\\\"checkpoint\\\",\\\"label\\\":\\\"base\\\"}\"}}\n\n",
                    "event: content_block_stop\ndata: {\"index\":0}\n\n",
                    "event: content_block_start\ndata: {\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_wr\",\"name\":\"patch\"}}\n\n",
                    "event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"op\\\":\\\"write\\\",\\\"path\\\":\\\"hello.txt\\\",\\\"content\\\":\\\"world\\\\n\\\"}\"}}\n\n",
                    "event: content_block_stop\ndata: {\"index\":1}\n\n",
                    "event: message_delta\ndata: {\"usage\":{\"output_tokens\":25}}\n\n",
                    "event: message_stop\ndata: {}\n\n"
                ),
                1 => concat!(
                    "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":150,\"cache_creation_input_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_sh\",\"name\":\"sh\"}}\n\n",
                    "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"cat hello.txt\\\"}\"}}\n\n",
                    "event: content_block_stop\ndata: {\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"usage\":{\"output_tokens\":12}}\n\n",
                    "event: message_stop\ndata: {}\n\n"
                ),
                _ => concat!(
                    "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":15,\"cache_read_input_tokens\":170,\"cache_creation_input_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Verified hello.txt = world\"}}\n\n",
                    "event: content_block_stop\ndata: {\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"usage\":{\"output_tokens\":10}}\n\n",
                    "event: message_stop\ndata: {}\n\n"
                ),
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            if n >= 2 {
                break;
            }
        }
    });

    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let mut specs = ProviderAuthSpec::builtin_registry();
    let ant = specs.get_mut("anthropic").unwrap();
    ant.wire = WireKind::AnthropicMessages;
    ant.base_url = format!("http://{addr}/v1");

    let vault = CredentialVault::new(dir.path().join("vault"));
    vault
        .upsert_account(AccountRecord {
            id: "ant-1".into(),
            provider: "anthropic".into(),
            label: "test".into(),
            method: AuthMethod::ApiKey,
            token: Some(TokenSet {
                access_token: "sk-ant-test".into(),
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
    let wire = Arc::new(WireClient::new(http, pool));

    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let tree = SessionTree::open_or_create(dir.path().join("sessions"), "e2e").unwrap();
    let ledger = ToolReceiptLedger::open_or_create(dir.path().join("rec.jsonl")).unwrap();
    let state = TaskState::new("e2e", "write hello");
    let id = AttemptIdentity::new("e2e", "r1", "t1");
    let ctx = Arc::new(ExecContext::new(
        &ws,
        SandboxPolicy::WorkspaceWrite,
        SandboxConfig::None,
        HookRunner::disabled(),
        blobs,
        tree,
        ledger,
        state,
        id.attempt_id.clone(),
    ));

    let state_path = dir.path().join("e2e.task.json");
    let mut agent = AgentLoop::new(wire, ctx.clone(), id, Some(state_path.clone()));
    let answer = agent
        .run_turn(
            &AgentConfig {
                provider: "anthropic".into(),
                model: "claude-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: Some(10),
                max_tokens: Some(512),
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "create hello.txt and check it",
            None,
        )
        .await
        .unwrap();

    assert_eq!(answer, "Verified hello.txt = world");
    assert_eq!(std::fs::read_to_string(ws.join("hello.txt")).unwrap(), "world\n");
    assert_eq!(agent.meter().turns, 3);
    assert!(agent.meter().cache_hit_ratio() > 0.65);
    assert!(ctx.task_state.lock().unwrap().changed_files.contains_key("hello.txt"));
    assert!(state_path.exists());
}

async fn setup_mock_openai_chat_agent(
    addr: std::net::SocketAddr,
) -> (tempfile::TempDir, Arc<ExecContext>, AgentLoop) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let mut specs = ProviderAuthSpec::builtin_registry();
    let oai = specs.get_mut("openai").unwrap();
    oai.wire = WireKind::OpenAiChat;
    oai.base_url = format!("http://{addr}/v1");

    let vault = CredentialVault::new(dir.path().join("vault"));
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
    let wire = Arc::new(WireClient::new(http, pool));
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let tree = SessionTree::open_or_create(dir.path().join("sessions"), "lim").unwrap();
    let ledger = ToolReceiptLedger::open_or_create(dir.path().join("rec.jsonl")).unwrap();
    let state = TaskState::new("lim", "limits test");
    let id = AttemptIdentity::new("lim", "r1", "t1");
    let ctx = Arc::new(ExecContext::new(
        &ws,
        SandboxPolicy::WorkspaceWrite,
        SandboxConfig::None,
        HookRunner::disabled(),
        blobs,
        tree,
        ledger,
        state,
        id.attempt_id.clone(),
    ));
    let state_path = dir.path().join("lim.task.json");
    let agent = AgentLoop::new(wire, ctx.clone(), id, Some(state_path));
    (dir, ctx, agent)
}

#[tokio::test]
async fn unlimited_max_turns_exceeds_24_steps_and_bounded_enforces_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = vec![0u8; 65536];
            let _ = sock.read(&mut buf).await;
            let sse = if step < 27 {
                let arg = json!({"cmd": format!("echo s{step}")}).to_string();
                let arg_esc = serde_json::to_string(&arg).unwrap();
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_{step}\",\"function\":{{\"name\":\"sh\",\"arguments\":{arg_esc}}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                )
            } else {
                "data: {\"choices\":[{\"delta\":{\"content\":\"ALL_28_DONE\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
    let answer = agent
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "run 28 steps",
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer, "ALL_28_DONE");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 28);

    let calls_bounded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let cb2 = calls_bounded.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener2.accept().await {
            let s = cb2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"b_{s}\",\"function\":{{\"name\":\"sh\",\"arguments\":\"{{\\\"cmd\\\":\\\"echo x\\\"}}\"}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr2).await;
    let err = agent2
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: Some(2),
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "stop at 2",
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, "exceeded max_turns (2)");
}

#[tokio::test]
async fn unbounded_turn_and_shell_cancel_cleanly_and_provider_400_passes_through() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_sleep\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"sleep 10\\\",\\\"timeout_s\\\":\\\"unlimited\\\"}\"}}]}},{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let _ = tx.send(true);
    });
    let started = std::time::Instant::now();
    let err = agent
        .run_turn_cancellable(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: Some(None),
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "cancel sleeping sh",
            Vec::new(),
            None,
            Some(rx),
        )
        .await
        .unwrap_err();
    assert_eq!(err, "turn cancelled");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));

    let listener_err = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_err = listener_err.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener_err.accept().await {
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":"max_tokens 250000 exceeds model limit 128000"}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr_err).await;
    let err400 = agent2
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: Some(250_000),
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "huge max tokens",
            None,
        )
        .await
        .unwrap_err();
    assert!(err400.contains("400"));
    assert!(err400.contains("exceeds model limit 128000"));
}

async fn read_http_json_body(sock: &mut tokio::net::TcpStream) -> Option<Value> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_len = 0usize;
    loop {
        if let Some(hend) = header_end {
            if raw.len() >= hend + content_len {
                return serde_json::from_slice(&raw[hend..hend + content_len]).ok();
            }
        }
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let hend = pos + 4;
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                header_end = Some(hend);
            }
        }
    }
}

#[tokio::test]
async fn loop_guard_nudges_once_and_allows_recovery() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_fallback = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_fallback_srv = saw_fallback.clone();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = read_http_json_body(&mut sock).await;
            if step == 3 {
                let has_nudge = body.as_ref().is_some_and(|v| {
                    v.to_string().contains("[loop guard fallback]")
                });
                saw_fallback_srv.store(has_nudge, std::sync::atomic::Ordering::SeqCst);
            }
            let sse = if step < 3 {
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_stuck\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo stuck\\\"}\"}}]}},{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            } else {
                "data: {\"choices\":[{\"delta\":{\"content\":\"RECOVERED\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let answer = agent
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "trigger loop recovery",
            Some(ev_tx),
        )
        .await
        .unwrap();

    assert_eq!(answer, "RECOVERED");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert!(saw_fallback.load(std::sync::atomic::Ordering::SeqCst));
    let mut stage1 = 0;
    while let Ok(ev) = ev_rx.try_recv() {
        if let AgentEvent::LoopFallback { stage: 1, .. } = ev {
            stage1 += 1;
        }
    }
    assert_eq!(stage1, 1);
}

#[tokio::test]
async fn loop_guard_aborts_cleanly_if_loop_continues_after_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let s = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = read_http_json_body(&mut sock).await;
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c_{s}\",\"function\":{{\"name\":\"sh\",\"arguments\":\"{{\\\"cmd\\\":\\\"echo stuck\\\"}}\"}}}}]}}}},{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let err = agent
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "stay stuck forever",
            Some(ev_tx),
        )
        .await
        .unwrap_err();

    assert!(err.starts_with("loop_detected (direct_repeat):"), "got {err}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 6);
    assert!(dir.path().join("lim.task.json").exists());
    let mut stages = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let AgentEvent::LoopFallback { stage, .. } = ev {
            stages.push(stage);
        }
    }
    assert_eq!(stages, vec![1, 2]);
}

#[tokio::test]
async fn model_assisted_compaction_preserves_handoff_and_falls_back_on_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let summary_saw_no_tools = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let summary_saw_no_tools_srv = summary_saw_no_tools.clone();
    let post_compact_body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let post_compact_body_srv = post_compact_body.clone();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let idx = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = read_http_json_body(&mut sock).await.unwrap();
            let has_tools = body.get("tools").is_some();
            let resp = if !has_tools {
                summary_saw_no_tools_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"1) Inspected target.rs L1-50\\n2) Keep security tests\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            } else {
                match idx {
                    0 => {
                        let finding = format!("Checked L1-50 of target.rs {}", "FINDING_PAD_".repeat(45));
                        let payload = serde_json::json!({
                            "choices": [{
                                "delta": {
                                    "content": finding,
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_s0",
                                        "function": {
                                            "name": "sh",
                                            "arguments": "{\"cmd\":\"sed -n '1,50p' target.rs || true\"}"
                                        }
                                    }]
                                },
                                "finish_reason": Value::Null
                            }]
                        });
                        let sse = format!(
                            "data: {payload}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    }
                    1 => {
                        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Checked L51-100\",\"tool_calls\":[{\"index\":0,\"id\":\"call_s1\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo STEP1_DONE\\\"}\"}}]},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    }
                    _ => {
                        *post_compact_body_srv.lock().unwrap() = body.to_string();
                        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"MODEL_HANDOFF_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        )
                    }
                }
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir, _ctx, mut agent) = setup_mock_openai_chat_agent(addr).await;
    let policy = CompactionPolicy {
        high_water_tokens: 120,
        pre_compact_tokens: 120,
        keep_recent_messages: 2,
        min_turns_between_compactions: 1,
    };
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let ans = agent
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: policy,
            },
            "inspect target.rs thoroughly",
            Some(ev_tx),
        )
        .await
        .unwrap();
    assert_eq!(ans, "MODEL_HANDOFF_OK");
    assert!(summary_saw_no_tools.load(std::sync::atomic::Ordering::SeqCst));
    let req_str = post_compact_body.lock().unwrap().clone();
    assert!(req_str.contains("[COMPACTED_CONTEXT]"), "missing compacted header: {req_str}");
    assert!(req_str.contains("1) Inspected target.rs L1-50"), "missing model handoff: {req_str}");
    assert!(req_str.contains("Checked L1-50 of target.rs"), "missing assistant finding: {req_str}");
    assert!(req_str.contains("sed -n '1,50p' target.rs"), "missing action trace: {req_str}");
    let mut compacted_events = 0usize;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, AgentEvent::ContextCompacted { .. }) {
            compacted_events += 1;
        }
    }
    assert!(compacted_events >= 1);

    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let fallback_body = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let fallback_body_srv = fallback_body.clone();
    let calls2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls2_srv = calls2.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener2.accept().await {
            let idx = calls2_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = read_http_json_body(&mut sock).await.unwrap();
            let resp = if body.get("tools").is_none() {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_string()
            } else if idx == 0 {
                let finding = format!("KEEP_THIS_FINDING {}", "FALLBACK_PAD_".repeat(45));
                let payload = serde_json::json!({
                    "choices": [{
                        "delta": {
                            "content": finding,
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_f0",
                                "function": {
                                    "name": "sh",
                                    "arguments": "{\"cmd\":\"echo PROBE_KEEP_CMD\"}"
                                }
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                });
                let sse = format!(
                    "data: {payload}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            } else if idx == 1 {
                let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_f1\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo F1\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            } else {
                *fallback_body_srv.lock().unwrap() = body.to_string();
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"FALLBACK_HANDOFF_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (_dir2, _ctx2, mut agent2) = setup_mock_openai_chat_agent(addr2).await;
    let ans2 = agent2
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: policy,
            },
            "test deterministic fallback",
            None,
        )
        .await
        .unwrap();
    assert_eq!(ans2, "FALLBACK_HANDOFF_OK");
    let fb_str = fallback_body.lock().unwrap().clone();
    assert!(fb_str.contains("KEEP_THIS_FINDING"), "missing fallback finding: {fb_str}");
    assert!(fb_str.contains("sh: echo PROBE_KEEP_CMD"), "missing fallback action trace: {fb_str}");
}

#[tokio::test]
async fn usage_jsonl_and_cow_branch_collapse_e2e() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();
    let saw_collapsed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_collapsed_srv = saw_collapsed.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let step = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = read_http_json_body(&mut sock).await;
            let sse = if step == 0 {
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_mut\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"echo corrupted > target.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            } else if step <= 3 {
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_fail\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"cat nonexistent_file_xyz\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
            } else {
                let has_collapse = body.as_ref().is_some_and(|v| {
                    let s = v.to_string();
                    s.contains("[loop guard fallback]") && s.contains("[branch collapsed")
                });
                saw_collapsed_srv.store(has_collapse, std::sync::atomic::Ordering::SeqCst);
                "data: {\"choices\":[{\"delta\":{\"content\":\"COLLAPSE_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let (dir, ctx, agent) = setup_mock_openai_chat_agent(addr).await;
    let ws = ctx.gate.workspace().to_path_buf();
    std::fs::write(ws.join("target.txt"), "clean-v1\n").unwrap();
    let usage_path = dir.path().join("test.usage.jsonl");
    let mut agent = agent
        .with_effort_mode(EffortMode::Adaptive)
        .with_usage_log_path(&usage_path);

    let ans = agent
        .run_turn(
            &AgentConfig {
                provider: "openai".into(),
                model: "gpt-test".into(),
                billing_policy: BillingPolicy::StrictIsolated,
                max_turns: None,
                max_tokens: None,
                reasoning_effort: Some("xhigh".into()),
                service_tier: None,
                stream_idle_timeout_s: None,
                system_prompt: None,
                turn_id: None,
                compaction_threshold_tokens: None,
                compaction: CompactionPolicy::default(),
            },
            "mutate then recover",
            None,
        )
        .await
        .unwrap();

    assert_eq!(ans, "COLLAPSE_OK");
    assert!(saw_collapsed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(agent.branch_collapses(), 1);
    assert_eq!(std::fs::read_to_string(ws.join("target.txt")).unwrap(), "clean-v1\n");
    let usage_lines: Vec<String> = std::fs::read_to_string(&usage_path)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(usage_lines.len(), 5);
}
