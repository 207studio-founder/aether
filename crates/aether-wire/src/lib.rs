pub mod anthropic;
pub mod client;
pub mod error;
pub mod google;
pub mod openai_chat;
pub mod openai_responses;
pub mod sse;

pub use anthropic::{anthropic_default_max_tokens, ANTHROPIC_REQUIRED_DEFAULT_MAX_TOKENS};
pub use client::{build_endpoint_and_body, WireClient, WireTimeouts};
pub use error::WireError;
pub use openai_chat::{CompletionRequest, StreamEvent};
pub use sse::{SseDecoder, SseFrame};

#[cfg(test)]
mod tests {
    use super::*;
    use aether_auth::{AccountPool, AccountRecord, AuthMethod, CredentialVault, ProviderAuthSpec, TokenSet};
    use aether_core::{Message, ToolCall, Usage};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn sse_decoder_handles_split_chunks_crlf_and_multiline_data() {
        let mut dec = SseDecoder::new();
        let raw = b"event: message\r\ndata: {\"a\":1,\r\ndata: \"b\":2}\r\n\r\n: keepalive\r\ndata: [DONE]\n\n";
        let mut frames = Vec::new();
        for chunk in raw.chunks(5) {
            frames.extend(dec.push(chunk).unwrap());
        }
        frames.extend(dec.finish().unwrap());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].event.as_deref(), Some("message"));
        assert_eq!(frames[0].data, "{\"a\":1,\n\"b\":2}");
        assert_eq!(frames[1].data, "[DONE]");
    }

    #[test]
    fn openai_chat_stream_assembles_tool_calls_and_usage() {
        let mut stream = openai_chat::OpenAiChatStream::default();
        let f1 = SseFrame {
            event: None,
            data: r#"{"choices":[{"delta":{"content":"Hi "}}]}"#.into(),
        };
        let f2 = SseFrame {
            event: None,
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"sh","arguments":"{\"cmd\":"}}]}}]}"#.into(),
        };
        let f3 = SseFrame {
            event: None,
            data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#.into(),
        };
        let f4 = SseFrame {
            event: None,
            data: r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":80}}}"#.into(),
        };
        let f5 = SseFrame {
            event: None,
            data: "[DONE]".into(),
        };

        let mut all = Vec::new();
        for f in [f1, f2, f3, f4, f5] {
            all.extend(stream.decode(&f).unwrap());
        }
        assert!(all.contains(&StreamEvent::TextDelta("Hi ".into())));
        assert!(all.contains(&StreamEvent::ToolCall(ToolCall {
            id: "c1".into(),
            name: "sh".into(),
            arguments: json!({"cmd": "ls"}),
        })));
        assert!(all.contains(&StreamEvent::Usage(Usage {
            input_tokens: 20,
            output_tokens: 20,
            cache_read_tokens: 80,
            cache_write_tokens: 0,
        })));
        assert!(all.contains(&StreamEvent::Done));
    }

    #[test]
    fn openai_responses_stream_decodes_text_function_and_usage() {
        let body = openai_responses::build_body(&CompletionRequest {
            model: "gpt-6.1-terra".into(),
            system_prompt: "sys".into(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            cache_anchor_index: None,
            cache_breakpoint_index: None,
            max_tokens: Some(1024),
            reasoning_effort: Some("medium".into()),
            prompt_cache_key: Some("aether:s-1".into()),
            service_tier: Some("priority".into()),
        });
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["reasoning"]["effort"], json!("medium"));
        assert_eq!(body["prompt_cache_key"], json!("aether:s-1"));
        assert_eq!(body["service_tier"], json!("priority"));

        let mut stream = openai_responses::OpenAiResponsesStream::default();
        let frames = vec![
            SseFrame {
                event: Some("response.output_text.delta".into()),
                data: r#"{"delta":"Hello"}"#.into(),
            },
            SseFrame {
                event: Some("response.output_item.added".into()),
                data: r#"{"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"patch"}}"#.into(),
            },
            SseFrame {
                event: Some("response.function_call_arguments.delta".into()),
                data: r#"{"item_id":"fc_1","delta":"{\"op\":\"read\",\"path\":\"a.rs\"}"}"#.into(),
            },
            SseFrame {
                event: Some("response.function_call_arguments.done".into()),
                data: r#"{"item_id":"fc_1","arguments":"{\"op\":\"read\",\"path\":\"a.rs\"}"}"#.into(),
            },
            SseFrame {
                event: Some("response.completed".into()),
                data: r#"{"response":{"usage":{"input_tokens":500,"output_tokens":30,"input_tokens_details":{"cached_tokens":450}}}}"#.into(),
            },
        ];
        let mut out = Vec::new();
        for f in frames {
            out.extend(stream.decode(&f).unwrap());
        }
        assert!(out.contains(&StreamEvent::TextDelta("Hello".into())));
        assert!(out.contains(&StreamEvent::ToolCall(ToolCall {
            id: "call_1".into(),
            name: "patch".into(),
            arguments: json!({"op": "read", "path": "a.rs"}),
        })));
        assert!(out.contains(&StreamEvent::Usage(Usage {
            input_tokens: 50,
            output_tokens: 30,
            cache_read_tokens: 450,
            cache_write_tokens: 0,
        })));
    }

    #[test]
    fn anthropic_request_sets_cache_breakpoints_and_decodes_stream() {
        let req = CompletionRequest {
            model: "claude-sonnet-4-5".into(),
            system_prompt: "sys".into(),
            messages: vec![Message::user_text("u1"), Message::assistant_text("a1"), Message::user_text("u2")],
            tools: vec![],
            cache_anchor_index: None,
            cache_breakpoint_index: Some(1),
            max_tokens: Some(1024),
            reasoning_effort: None,
            prompt_cache_key: None,
            service_tier: None,
        };
        let body = anthropic::build_body(&req);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][1]["content"][0]["cache_control"]["type"], "ephemeral");

        let mut stream = anthropic::AnthropicStream::default();
        let frames = vec![
            SseFrame {
                event: Some("message_start".into()),
                data: r#"{"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":200,"cache_creation_input_tokens":50}}}"#.into(),
            },
            SseFrame {
                event: Some("content_block_start".into()),
                data: r#"{"index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"sh"}}"#.into(),
            },
            SseFrame {
                event: Some("content_block_delta".into()),
                data: r#"{"index":0,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"pwd\"}"}}"#.into(),
            },
            SseFrame {
                event: Some("content_block_stop".into()),
                data: r#"{"index":0}"#.into(),
            },
            SseFrame {
                event: Some("message_delta".into()),
                data: r#"{"usage":{"output_tokens":15}}"#.into(),
            },
            SseFrame {
                event: Some("message_stop".into()),
                data: r#"{}"#.into(),
            },
        ];
        let mut out = Vec::new();
        for f in frames {
            out.extend(stream.decode(&f).unwrap());
        }
        assert!(out.contains(&StreamEvent::ToolCall(ToolCall {
            id: "tu_1".into(),
            name: "sh".into(),
            arguments: json!({"cmd": "pwd"}),
        })));
        assert!(out.contains(&StreamEvent::Usage(Usage {
            input_tokens: 10,
            output_tokens: 15,
            cache_read_tokens: 200,
            cache_write_tokens: 50,
        })));
    }

    #[test]
    fn google_stream_decodes_function_calls_and_cached_tokens() {
        let mut stream = google::GoogleStream::default();
        let f = SseFrame {
            event: None,
            data: r#"{"candidates":[{"content":{"parts":[{"text":"Done"},{"functionCall":{"name":"sh","args":{"cmd":"echo 1"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":300,"candidatesTokenCount":12,"cachedContentTokenCount":250}}"#.into(),
        };
        let events = stream.decode(&f).unwrap();
        assert!(events.iter().any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "Done")));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCall(tc) if tc.name == "sh")));
        assert!(events.contains(&StreamEvent::Usage(Usage {
            input_tokens: 50,
            output_tokens: 12,
            cache_read_tokens: 250,
            cache_write_tokens: 0,
        })));
    }

    #[tokio::test]
    async fn wire_client_fails_over_on_429_to_healthy_account() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let c = calls_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if c == 0 {
                    let body = "rate limited";
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    break;
                }
            }
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        for (id, tok) in [("acc1", "tok1"), ("acc2", "tok2")] {
            vault
                .upsert_account(AccountRecord {
                    id: id.into(),
                    provider: "openai".into(),
                    label: id.into(),
                    method: AuthMethod::ApiKey,
                    token: Some(TokenSet {
                        access_token: tok.into(),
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
        }
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = aether_auth::WireKind::OpenAiChat;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let client = WireClient::new(http, pool);

        let mut rx = client
            .stream_completion(
                "openai",
                CompletionRequest {
                    model: "gpt-test".into(),
                    system_prompt: "sys".into(),
                    messages: vec![Message::user_text("hi")],
                    tools: vec![],
                    cache_anchor_index: None,
            cache_breakpoint_index: None,
                    max_tokens: Some(128),
                    reasoning_effort: None,
                    prompt_cache_key: None,
                    service_tier: None,
                },
            )
            .await
            .unwrap();

        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn sse_decoder_rejects_invalid_utf8_and_oversized_lines() {
        let mut dec = SseDecoder::new();
        assert!(matches!(dec.push(b"data: \xff\n\n"), Err(WireError::InvalidUtf8)));

        let mut dec2 = SseDecoder::new();
        let big = vec![b'a'; 3 * 1024 * 1024];
        assert!(matches!(dec2.push(&big), Err(WireError::FrameTooLarge)));
    }

    #[tokio::test]
    async fn truncated_sse_stream_returns_stream_closed_without_executing_partial_tools() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let partial = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"sh\",\"arguments\":\"{\\\"cmd\\\":\\\"echo pwn\\\"}\"}}]}}]}\n\ndata: {\"choices\":[";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                partial.len(),
                partial
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "a1".into(),
                provider: "openai".into(),
                label: "a1".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "tok".into(),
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
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = aether_auth::WireKind::OpenAiChat;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let client = WireClient::new(http, pool);

        let mut rx = client
            .stream_completion(
                "openai",
                CompletionRequest {
                    model: "gpt".into(),
                    system_prompt: "sys".into(),
                    messages: vec![Message::user_text("hi")],
                    tools: vec![],
                    cache_anchor_index: None,
            cache_breakpoint_index: None,
                    max_tokens: Some(64),
                    reasoning_effort: None,
                    prompt_cache_key: None,
                    service_tier: None,
                },
            )
            .await
            .unwrap();

        let mut saw_tool = false;
        let mut saw_err = false;
        while let Some(item) = rx.recv().await {
            match item {
                Ok(StreamEvent::ToolCall(_)) => saw_tool = true,
                Ok(_) => {}
                Err(_) => saw_err = true,
            }
        }
        assert!(!saw_tool);
        assert!(saw_err);
    }

    #[tokio::test]
    async fn wire_client_retries_transient_503_and_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let c = calls_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if c == 0 {
                    let body = "upstream busy";
                    let resp = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    break;
                }
            }
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "a1".into(),
                provider: "openai".into(),
                label: "a1".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "tok".into(),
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
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = aether_auth::WireKind::OpenAiChat;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let client = WireClient::new(http, pool);

        let mut rx = client
            .stream_completion(
                "openai",
                CompletionRequest {
                    model: "gpt".into(),
                    system_prompt: "sys".into(),
                    messages: vec![Message::user_text("hi")],
                    tools: vec![],
                    cache_anchor_index: None,
            cache_breakpoint_index: None,
                    max_tokens: Some(64),
                    reasoning_effort: None,
                    prompt_cache_key: None,
                    service_tier: None,
                },
            )
            .await
            .unwrap();

        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "recovered");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn multimodal_blocks_and_anthropic_tool_cache_serialize_cleanly() {
        let msg = Message::user_with_media("look", vec![("image/png".into(), "AAAA".into())]);
        let req = CompletionRequest {
            model: "test-model".into(),
            system_prompt: "sys".into(),
            messages: vec![msg],
            tools: aether_core::builtin_tools(),
            cache_anchor_index: None,
            cache_breakpoint_index: Some(0),
            max_tokens: Some(256),
            reasoning_effort: None,
            prompt_cache_key: None,
            service_tier: None,
        };

        let oai_resp = openai_responses::build_body(&req);
        assert_eq!(oai_resp["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            oai_resp["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,AAAA"
        );

        let ant = anthropic::build_body(&req);
        assert_eq!(ant["tools"].as_array().unwrap().last().unwrap()["cache_control"]["type"], "ephemeral");
        assert_eq!(ant["messages"][0]["content"][1]["type"], "image");
        assert_eq!(ant["messages"][0]["content"][1]["source"]["data"], "AAAA");
        assert_eq!(ant["messages"][0]["content"][1]["cache_control"]["type"], "ephemeral");

        let goog = google::build_body(&req);
        assert_eq!(goog["contents"][0]["parts"][1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(goog["contents"][0]["parts"][1]["inlineData"]["data"], "AAAA");

        let chat = openai_chat::build_body(&req);
        assert_eq!(chat["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(
            chat["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );

        let mut incomplete_stream = openai_responses::OpenAiResponsesStream::default();
        let added = SseFrame {
            event: Some("response.output_item.added".into()),
            data: r#"{"item":{"id":"fc_inc","type":"function_call","call_id":"c_inc","name":"sh"}}"#.into(),
        };
        let inc = SseFrame {
            event: Some("response.incomplete".into()),
            data: r#"{"response":{"usage":{"input_tokens":100,"output_tokens":40,"input_tokens_details":{"cached_tokens":20}}}}"#.into(),
        };
        assert!(incomplete_stream.decode(&added).unwrap().is_empty());
        let evs = incomplete_stream.decode(&inc).unwrap();
        assert!(evs.contains(&StreamEvent::Done));
        assert!(incomplete_stream.is_complete());
    }

    fn test_req(max_tokens: Option<u32>) -> CompletionRequest {
        CompletionRequest {
            model: "test-model".into(),
            system_prompt: "sys".into(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            cache_anchor_index: None,
            cache_breakpoint_index: None,
            max_tokens,
            reasoning_effort: None,
            prompt_cache_key: None,
            service_tier: None,
        }
    }

    #[test]
    fn wire_builders_omit_or_forward_unclamped_max_tokens_correctly() {
        let unbounded = test_req(None);
        let oai_chat = openai_chat::build_body(&unbounded);
        assert!(oai_chat.get("max_tokens").is_none());

        let oai_resp = openai_responses::build_body(&unbounded);
        assert!(oai_resp.get("max_output_tokens").is_none());

        let goog = google::build_body(&unbounded);
        assert!(goog.get("generationConfig").is_none());

        let ant = anthropic::build_body(&unbounded);
        assert_eq!(ant["max_tokens"], json!(ANTHROPIC_REQUIRED_DEFAULT_MAX_TOKENS));

        let large = test_req(Some(250_000));
        assert_eq!(openai_chat::build_body(&large)["max_tokens"], json!(250_000));
        assert_eq!(
            openai_responses::build_body(&large)["max_output_tokens"],
            json!(250_000)
        );
        assert_eq!(
            google::build_body(&large)["generationConfig"]["maxOutputTokens"],
            json!(250_000)
        );
        assert_eq!(anthropic::build_body(&large)["max_tokens"], json!(250_000));
    }

    async fn setup_wire_client(
        addr: std::net::SocketAddr,
        timeouts: WireTimeouts,
    ) -> (tempfile::TempDir, WireClient) {
        setup_wire_client_for(addr, timeouts, aether_auth::WireKind::OpenAiChat).await
    }

    async fn setup_wire_client_for(
        addr: std::net::SocketAddr,
        timeouts: WireTimeouts,
        wire: aether_auth::WireKind,
    ) -> (tempfile::TempDir, WireClient) {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "a1".into(),
                provider: "openai".into(),
                label: "a1".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "tok".into(),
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
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = wire;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        (dir, WireClient::with_timeouts(http, pool, timeouts))
    }

    #[tokio::test]
    async fn wire_client_provider_400_cap_error_fails_fast_without_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                calls_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"error":{"message":"max_tokens exceeds provider limit"}}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (_dir, client) = setup_wire_client(addr, WireTimeouts::default()).await;
        let err = client
            .stream_completion("openai", test_req(Some(250_000)))
            .await
            .unwrap_err();
        match err {
            WireError::ApiStatus { status, body } => {
                assert_eq!(status, 400);
                assert!(body.contains("max_tokens exceeds provider limit"));
            }
            other => panic!("expected ApiStatus 400, got {other:?}"),
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wire_client_stream_idle_timeout_vs_unlimited_and_cancel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let sse1 = "data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n";
                let sse2 = "data: {\"choices\":[{\"delta\":{\"content\":\" second\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let total_len = sse1.len() + sse2.len();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n{sse1}"
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(220)).await;
                let _ = sock.write_all(sse2.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let (_dir1, bounded_client) = setup_wire_client(
            addr,
            WireTimeouts {
                stream_idle_timeout: Some(std::time::Duration::from_millis(80)),
            },
        )
        .await;
        let mut rx_bounded = bounded_client
            .stream_completion("openai", test_req(None))
            .await
            .unwrap();
        let mut saw_idle_err = false;
        while let Some(item) = rx_bounded.recv().await {
            if matches!(item, Err(WireError::StreamIdleTimeout(_))) {
                saw_idle_err = true;
            }
        }
        assert!(saw_idle_err);

        let (_dir2, unbounded_client) = setup_wire_client(
            addr,
            WireTimeouts {
                stream_idle_timeout: None,
            },
        )
        .await;
        let mut rx_unbounded = unbounded_client
            .stream_completion("openai", test_req(None))
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(item) = rx_unbounded.recv().await {
            if let StreamEvent::TextDelta(d) = item.unwrap() {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "first second");

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut rx_cancel = unbounded_client
            .stream_completion_with_options("openai", test_req(None), Some(None), Some(cancel_rx))
            .await
            .unwrap();
        let _ = rx_cancel.recv().await.unwrap().unwrap();
        let _ = cancel_tx.send(true);
        let mut saw_cancel = false;
        while let Some(item) = rx_cancel.recv().await {
            if matches!(item, Err(WireError::Cancelled)) {
                saw_cancel = true;
                break;
            }
        }
        assert!(saw_cancel);
    }

    #[tokio::test]
    async fn wire_client_ttfb_hang_times_out_or_cancels_and_anthropic_default_tracks_model() {
        assert_eq!(anthropic_default_max_tokens("claude-3-haiku-20240307"), 4_096);
        assert_eq!(anthropic_default_max_tokens("claude-3-5-haiku-20241022"), 8_192);
        assert_eq!(anthropic_default_max_tokens("claude-sonnet-5-5"), 16_384);
        assert_eq!(
            anthropic::build_body(&test_req(Some(64_000)))["max_tokens"],
            json!(64_000)
        );

        let goog_with_tools = google::build_body(&CompletionRequest {
            tools: aether_core::builtin_tools(),
            ..test_req(None)
        });
        let decls = goog_with_tools["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0]["name"], json!("exec"));
        assert_eq!(decls[0]["parameters"]["properties"]["timeout_s"]["type"], json!("integer"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                held.push(sock);
            }
        });

        let (_dir1, bounded_client) = setup_wire_client(
            addr,
            WireTimeouts {
                stream_idle_timeout: Some(std::time::Duration::from_millis(80)),
            },
        )
        .await;
        let ttfb_err = bounded_client
            .stream_completion("openai", test_req(None))
            .await
            .unwrap_err();
        assert!(matches!(ttfb_err, WireError::StreamIdleTimeout(_)));

        let (_dir2, unbounded_client) = setup_wire_client(
            addr,
            WireTimeouts {
                stream_idle_timeout: None,
            },
        )
        .await;
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            let _ = tx.send(true);
        });
        let cancel_err = unbounded_client
            .stream_completion_with_options("openai", test_req(None), Some(None), Some(rx))
            .await
            .unwrap_err();
        assert!(matches!(cancel_err, WireError::Cancelled));
    }

    #[test]
    fn anthropic_merges_consecutive_user_roles_after_compaction_and_steer() {
        let req = CompletionRequest {
            model: "claude-sonnet-5-5".into(),
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("[COMPACTED_CONTEXT]\nsummary"),
                Message::user_text("kept user msg"),
                Message::assistant_blocks(vec![aether_core::ContentBlock::ToolUse(ToolCall {
                    id: "c1".into(),
                    name: "sh".into(),
                    arguments: json!({"cmd": "ls"}),
                })]),
                Message::tool_results(vec![aether_core::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "sh".into(),
                    output: "ok".into(),
                    is_error: false,
                }]),
                Message::user_text("[Additional guidance]\ncheck edge cases"),
            ],
            tools: aether_core::builtin_tools(),
            cache_anchor_index: Some(0),
            cache_breakpoint_index: Some(4),
            max_tokens: Some(1024),
            reasoning_effort: None,
            prompt_cache_key: None,
            service_tier: None,
        };
        let body = anthropic::build_body(&req);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[0]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");

        let mut total_cc = 0usize;
        if body["system"][0].get("cache_control").is_some() {
            total_cc += 1;
        }
        for t in body["tools"].as_array().unwrap() {
            if t.get("cache_control").is_some() {
                total_cc += 1;
            }
        }
        for m in msgs {
            for b in m["content"].as_array().unwrap() {
                if b.get("cache_control").is_some() {
                    total_cc += 1;
                }
            }
        }
        assert!(total_cc <= 4, "exceeded 4 cache_control blocks: {total_cc}");
    }

    #[test]
    fn wire_error_detects_context_overflow() {
        let overflow = WireError::ApiStatus {
            status: 400,
            body: r#"{"error":{"code":"context_length_exceeded"}}"#.into(),
        };
        assert!(overflow.is_context_overflow());
        let other = WireError::ApiStatus {
            status: 500,
            body: "internal".into(),
        };
        assert!(!other.is_context_overflow());
    }

    #[test]
    fn openai_responses_replays_reasoning_in_order_and_guards_mismatch_or_orphan() {
        let bare = openai_responses::build_body(&test_req(None));
        assert!(bare.get("include").is_none());

        let reasoning_ok = aether_core::ReasoningBlock {
            id: Some("rs_1".into()),
            encrypted_content: Some("enc_1".into()),
            summary: vec![json!({"type": "summary_text", "text": "plan"})],
            model: Some("gpt-6.3-astra".into()),
        };
        let reasoning_wrong_model = aether_core::ReasoningBlock {
            id: Some("rs_other".into()),
            encrypted_content: Some("enc_other".into()),
            summary: vec![],
            model: Some("gpt-6.1-terra".into()),
        };
        let reasoning_orphan = aether_core::ReasoningBlock {
            id: Some("rs_orphan".into()),
            encrypted_content: Some("enc_orphan".into()),
            summary: vec![],
            model: Some("gpt-6.3-astra".into()),
        };

        let req = CompletionRequest {
            model: "gpt-6.3-astra".into(),
            system_prompt: "sys".into(),
            messages: vec![
                Message::user_text("hi"),
                Message::assistant_blocks(vec![
                    aether_core::ContentBlock::Reasoning(reasoning_ok),
                    aether_core::ContentBlock::ToolUse(ToolCall {
                        id: "c1".into(),
                        name: "sh".into(),
                        arguments: json!({"cmd": "ls"}),
                    }),
                ]),
                Message::tool_results(vec![aether_core::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "sh".into(),
                    output: "ok".into(),
                    is_error: false,
                }]),
                Message::assistant_blocks(vec![
                    aether_core::ContentBlock::Reasoning(reasoning_wrong_model),
                    aether_core::ContentBlock::Text {
                        text: "switched".into(),
                    },
                ]),
                Message::assistant_blocks(vec![aether_core::ContentBlock::Reasoning(
                    reasoning_orphan,
                )]),
            ],
            tools: aether_core::builtin_tools(),
            cache_anchor_index: None,
            cache_breakpoint_index: None,
            max_tokens: None,
            reasoning_effort: Some("high".into()),
            prompt_cache_key: Some("aether:t1:e0".into()),
            service_tier: None,
        };

        let body = openai_responses::build_body(&req);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["id"], "rs_1");
        assert_eq!(input[1]["encrypted_content"], "enc_1");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "c1");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[4]["role"], "assistant");
        assert_eq!(input[4]["content"], "switched");
    }

    #[test]
    fn openai_responses_stream_decodes_reasoning_once_and_other_wires_omit_it() {
        let mut s1 = openai_responses::OpenAiResponsesStream::default();
        let done_item = SseFrame {
            event: Some("response.output_item.done".into()),
            data: r#"{"item":{"id":"rs_a","type":"reasoning","summary":[{"type":"summary_text","text":"s"}],"encrypted_content":"enc_a"}}"#.into(),
        };
        let completed_dup = SseFrame {
            event: Some("response.completed".into()),
            data: r#"{"response":{"output":[{"id":"rs_a","type":"reasoning","summary":[],"encrypted_content":"enc_a"}],"usage":{"input_tokens":100,"output_tokens":20,"input_tokens_details":{"cached_tokens":50}}}}"#.into(),
        };
        let ev1 = s1.decode(&done_item).unwrap();
        assert_eq!(ev1.len(), 1);
        match &ev1[0] {
            StreamEvent::Reasoning(r) => {
                assert_eq!(r.id.as_deref(), Some("rs_a"));
                assert_eq!(r.encrypted_content.as_deref(), Some("enc_a"));
                assert_eq!(r.summary.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let ev2 = s1.decode(&completed_dup).unwrap();
        assert!(!ev2.iter().any(|e| matches!(e, StreamEvent::Reasoning(_))));

        let mut s2 = openai_responses::OpenAiResponsesStream::default();
        let ev_fb = s2.decode(&completed_dup).unwrap();
        assert_eq!(
            ev_fb
                .iter()
                .filter(|e| matches!(e, StreamEvent::Reasoning(_)))
                .count(),
            1
        );

        let req = CompletionRequest {
            model: "m".into(),
            system_prompt: "sys".into(),
            messages: vec![Message::assistant_blocks(vec![
                aether_core::ContentBlock::Reasoning(aether_core::ReasoningBlock {
                    id: Some("rs_1".into()),
                    encrypted_content: Some("enc_1".into()),
                    summary: vec![],
                    model: None,
                }),
                aether_core::ContentBlock::Text { text: "hi".into() },
            ])],
            tools: vec![],
            cache_anchor_index: None,
            cache_breakpoint_index: None,
            max_tokens: Some(64),
            reasoning_effort: None,
            prompt_cache_key: None,
            service_tier: None,
        };
        assert_eq!(openai_chat::build_body(&req)["messages"][1]["content"], "hi");
        assert_eq!(
            anthropic::build_body(&req)["messages"][0]["content"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            google::build_body(&req)["contents"][0]["parts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn wire_client_responses_sends_session_id_header_from_prompt_cache_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(tokio::sync::Mutex::new(String::new()));
        let cap_srv = captured.clone();

        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *cap_srv.lock().await = String::from_utf8_lossy(&buf[..n]).into_owned();
                let sse = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "a1".into(),
                provider: "openai".into(),
                label: "a1".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "tok".into(),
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
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = aether_auth::WireKind::OpenAiResponses;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let client = WireClient::new(http, pool);

        let mut req = test_req(None);
        req.prompt_cache_key = Some("aether:s-1:e0".into());
        let mut rx = client.stream_completion("openai", req).await.unwrap();
        while let Some(item) = rx.recv().await {
            let _ = item.unwrap();
        }
        let raw_req = captured.lock().await.to_ascii_lowercase();
        assert!(
            raw_req.contains("session_id: aether:s-1:e0"),
            "missing session_id header in:\n{raw_req}"
        );
    }

    #[test]
    fn openai_responses_classifies_overloaded_sse_error_as_503() {
        let mut dec = openai_responses::OpenAiResponsesStream::default();
        let err_frame = SseFrame {
            event: Some("error".into()),
            data: r#"{"type":"error","sequence_number":3,"error":{"message":"Our servers are currently overloaded. Please try again later.","type":"service_unavailable_error","param":null,"code":"server_is_overloaded"}}"#.into(),
        };
        let err = dec.decode(&err_frame).unwrap_err();
        match err {
            WireError::ApiStatus { status, .. } => assert_eq!(status, 503),
            other => panic!("expected ApiStatus 503, got {other:?}"),
        }

        let invalid_frame = SseFrame {
            event: Some("error".into()),
            data: r#"{"type":"error","error":{"type":"invalid_request_error","code":"invalid_model"}}"#
                .into(),
        };
        let err400 = dec.decode(&invalid_frame).unwrap_err();
        match err400 {
            WireError::ApiStatus { status, .. } => assert_eq!(status, 400),
            other => panic!("expected ApiStatus 400, got {other:?}"),
        }
    }

    async fn serve_sse_then_hold(
        frames: Vec<(String, u64)>,
    ) -> (std::net::SocketAddr, tokio::sync::oneshot::Receiver<std::time::Duration>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65_536];
            let _ = sock.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await.unwrap();
            for (frame, delay_ms) in frames {
                if delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                sock.write_all(frame.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
            let held_at = std::time::Instant::now();
            let mut sink = [0u8; 256];
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(30), sock.read(&mut sink)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                    Ok(Ok(_)) => continue,
                }
            }
            let _ = closed_tx.send(held_at.elapsed());
        });
        (addr, closed_rx)
    }

    async fn drain_until_closed(
        rx: &mut tokio::sync::mpsc::Receiver<Result<StreamEvent, WireError>>,
    ) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let deadline = std::time::Duration::from_secs(5);
        loop {
            let next = tokio::time::timeout(deadline, rx.recv())
                .await
                .expect("stream task must close the channel promptly after the terminal event");
            match next {
                Some(Ok(ev)) => events.push(ev),
                Some(Err(e)) => panic!("unexpected stream error after terminal event: {e}"),
                None => return events,
            }
        }
    }

    #[tokio::test]
    async fn completed_streams_close_promptly_while_server_holds_socket_open() {
        let chat = vec![
            ("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n".to_string(), 0),
            ("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(), 0),
            ("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n".to_string(), 300),
            ("data: [DONE]\n\n".to_string(), 0),
        ];
        let anthropic = vec![
            ("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":9}}}\n\n".to_string(), 0),
            ("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".to_string(), 0),
            ("event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4}}\n\n".to_string(), 0),
            ("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(), 0),
        ];
        let responses = vec![
            ("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_string(), 0),
            ("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n".to_string(), 0),
        ];
        let cases = [
            (aether_auth::WireKind::OpenAiChat, chat, Usage { input_tokens: 7, output_tokens: 2, cache_read_tokens: 0, cache_write_tokens: 0 }),
            (aether_auth::WireKind::AnthropicMessages, anthropic, Usage { input_tokens: 9, output_tokens: 4, cache_read_tokens: 0, cache_write_tokens: 0 }),
            (aether_auth::WireKind::OpenAiResponses, responses, Usage { input_tokens: 5, output_tokens: 3, cache_read_tokens: 0, cache_write_tokens: 0 }),
        ];
        for (wire, frames, usage) in cases {
            let (addr, closed_rx) = serve_sse_then_hold(frames).await;
            let (_dir, client) = setup_wire_client_for(
                addr,
                WireTimeouts {
                    stream_idle_timeout: Some(std::time::Duration::from_secs(120)),
                },
                wire,
            )
            .await;
            let mut rx = client.stream_completion("openai", test_req(None)).await.unwrap();
            let events = drain_until_closed(&mut rx).await;
            assert_eq!(
                events,
                vec![
                    StreamEvent::TextDelta("hi".into()),
                    StreamEvent::Usage(usage),
                    StreamEvent::Done
                ],
                "{wire:?}"
            );
            let held_for = tokio::time::timeout(std::time::Duration::from_secs(5), closed_rx)
                .await
                .unwrap_or_else(|_| panic!("{wire:?}: client never closed the completed stream"))
                .unwrap();
            assert!(held_for < std::time::Duration::from_secs(5), "{wire:?}: {held_for:?}");
        }
    }

    #[tokio::test]
    async fn chat_stream_without_done_still_fails_closed_after_finish_reason() {
        let frames = vec![
            ("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"exec\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(), 0),
            ("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(), 0),
        ];
        let (addr, _closed_rx) = serve_sse_then_hold(frames).await;
        let (_dir, client) = setup_wire_client_for(
            addr,
            WireTimeouts {
                stream_idle_timeout: Some(std::time::Duration::from_secs(1)),
            },
            aether_auth::WireKind::OpenAiChat,
        )
        .await;
        let mut rx = client.stream_completion("openai", test_req(None)).await.unwrap();
        let mut saw_done = false;
        let mut terminal_err = None;
        while let Some(item) = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("idle timeout must end a stream that never sent [DONE]")
        {
            match item {
                Ok(StreamEvent::Done) => saw_done = true,
                Ok(_) => {}
                Err(e) => terminal_err = Some(e),
            }
        }
        assert!(!saw_done);
        assert!(matches!(terminal_err, Some(WireError::StreamIdleTimeout(_))), "{terminal_err:?}");
    }

    #[test]
    fn wire_error_parses_retry_after_from_sse_payloads_and_anthropic_error_frames() {
        let astra_503 = WireError::ApiStatus {
            status: 503,
            body: r#"{"type":"error","sequence_number":3550,"error":{"message":"Our servers are currently overloaded. Please try again later.","type":"service_unavailable_error","param":null,"code":"server_is_overloaded","headers":{"retry-after":"374","retry-after-ms":"374000"}}}"#.into(),
        };
        assert_eq!(astra_503.retry_after(), Some(std::time::Duration::from_secs(374)));
        assert!(astra_503.is_retryable_mid_stream());
        assert!(astra_503.is_account_overload_or_rate_limit());

        let ms_only = WireError::ApiStatus {
            status: 503,
            body: r#"{"response":{"error":{"headers":{"Retry-After-Ms":"250"}}}}"#.into(),
        };
        assert_eq!(ms_only.retry_after(), Some(std::time::Duration::from_millis(250)));

        let clamped = WireError::ApiStatus {
            status: 429,
            body: r#"{"error":{"retry_after":999999}}"#.into(),
        };
        assert_eq!(clamped.retry_after(), Some(std::time::Duration::from_secs(3600)));

        let zero_ignored = WireError::ApiStatus {
            status: 503,
            body: r#"{"error":{"headers":{"retry-after":"0","retry-after-ms":"0"}}}"#.into(),
        };
        assert_eq!(zero_ignored.retry_after(), None);

        let bad_req = WireError::ApiStatus {
            status: 400,
            body: r#"{"error":{"type":"invalid_request_error"}}"#.into(),
        };
        assert!(!bad_req.is_retryable_mid_stream());

        let mut ant = anthropic::AnthropicStream::default();
        let ant_err = ant
            .decode(&SseFrame {
                event: Some("error".into()),
                data: r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
            })
            .unwrap_err();
        assert!(matches!(ant_err, WireError::ApiStatus { status: 503, .. }));
    }

    #[tokio::test]
    async fn wire_client_cools_down_account_on_mid_stream_503_for_failover() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_auth = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = seen_auth.clone();

        tokio::spawn(async move {
            let mut idx = 0usize;
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let auth_hdr = raw
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                seen_srv.lock().await.push(auth_hdr);
                let sse = if idx == 0 {
                    concat!(
                        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                        "event: error\ndata: {\"type\":\"error\",\"sequence_number\":3550,\"error\":{\"type\":\"service_unavailable_error\",\"code\":\"server_is_overloaded\",\"headers\":{\"retry-after\":\"374\",\"retry-after-ms\":\"374000\"}}}\n\n"
                    )
                } else {
                    concat!(
                        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"from-acct-2\"}\n\n",
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                    )
                };
                idx += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                if idx >= 2 {
                    break;
                }
            }
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        for (id, tok) in [("acc1", "tok1"), ("acc2", "tok2")] {
            vault
                .upsert_account(AccountRecord {
                    id: id.into(),
                    provider: "openai".into(),
                    label: id.into(),
                    method: AuthMethod::ApiKey,
                    token: Some(TokenSet {
                        access_token: tok.into(),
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
        }
        let mut specs = ProviderAuthSpec::builtin_registry();
        let oai = specs.get_mut("openai").unwrap();
        oai.wire = aether_auth::WireKind::OpenAiResponses;
        oai.base_url = format!("http://{addr}/v1");

        let http = reqwest::Client::new();
        let pool = Arc::new(AccountPool::load(vault, specs, http.clone()).unwrap());
        let client = WireClient::new(http, pool);

        let mut rx1 = client.stream_completion("openai", test_req(None)).await.unwrap();
        let mut saw_err = None;
        while let Some(ev) = rx1.recv().await {
            if let Err(e) = ev {
                saw_err = Some(e);
            }
        }
        assert!(matches!(saw_err, Some(WireError::ApiStatus { status: 503, .. })));
        assert_eq!(
            client.healthy_account_count_for_billing("openai", aether_auth::BillingPolicy::StrictIsolated),
            1
        );

        let mut rx2 = client.stream_completion("openai", test_req(None)).await.unwrap();
        let mut text = String::new();
        while let Some(ev) = rx2.recv().await {
            if let StreamEvent::TextDelta(d) = ev.unwrap() {
                text.push_str(&d);
            }
        }
        assert_eq!(text, "from-acct-2");
        let auths = seen_auth.lock().await;
        assert_eq!(auths.len(), 2);
        assert_ne!(auths[0], auths[1]);
    }
}
