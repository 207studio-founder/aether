pub mod anthropic;
pub mod client;
pub mod error;
pub mod google;
pub mod openai_chat;
pub mod openai_responses;
pub mod sse;

pub use client::{build_endpoint_and_body, WireClient};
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
            cache_breakpoint_index: None,
            max_tokens: 1024,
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
            cache_breakpoint_index: Some(1),
            max_tokens: 1024,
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
                    cache_breakpoint_index: None,
                    max_tokens: 128,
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
                    cache_breakpoint_index: None,
                    max_tokens: 64,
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
                    cache_breakpoint_index: None,
                    max_tokens: 64,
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
            cache_breakpoint_index: Some(0),
            max_tokens: 256,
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
}
