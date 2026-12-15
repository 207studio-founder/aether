use crate::anthropic::{self, AnthropicStream};
use crate::error::WireError;
use crate::google::{self, GoogleStream};
use crate::openai_chat::{self, CompletionRequest, OpenAiChatStream, StreamEvent};
use crate::openai_responses::{self, OpenAiResponsesStream};
use crate::sse::SseDecoder;
use aether_auth::{AccountPool, ProviderAuthSpec, WireKind};
use futures::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub struct WireClient {
    http: reqwest::Client,
    pool: Arc<AccountPool>,
}

enum ProtocolDecoder {
    OpenAiChat(OpenAiChatStream),
    OpenAiResponses(OpenAiResponsesStream),
    Anthropic(AnthropicStream),
    Google(GoogleStream),
}

impl ProtocolDecoder {
    fn for_wire(wire: WireKind) -> Self {
        match wire {
            WireKind::OpenAiChat => Self::OpenAiChat(OpenAiChatStream::default()),
            WireKind::OpenAiResponses => Self::OpenAiResponses(OpenAiResponsesStream::default()),
            WireKind::AnthropicMessages => Self::Anthropic(AnthropicStream::default()),
            WireKind::GoogleGenAi => Self::Google(GoogleStream::default()),
        }
    }

    fn decode(&mut self, frame: &crate::sse::SseFrame) -> Result<Vec<StreamEvent>, WireError> {
        match self {
            Self::OpenAiChat(s) => s.decode(frame),
            Self::OpenAiResponses(s) => s.decode(frame),
            Self::Anthropic(s) => s.decode(frame),
            Self::Google(s) => s.decode(frame),
        }
    }

    fn finish(&mut self) -> Vec<StreamEvent> {
        match self {
            Self::OpenAiChat(s) => s.finish(),
            Self::OpenAiResponses(s) => s.finish(),
            Self::Anthropic(s) => s.finish(),
            Self::Google(s) => s.finish(),
        }
    }

    fn is_complete(&self) -> bool {
        match self {
            Self::OpenAiChat(s) => s.is_complete(),
            Self::OpenAiResponses(s) => s.is_complete(),
            Self::Anthropic(s) => s.is_complete(),
            Self::Google(s) => s.is_complete(),
        }
    }
}

impl WireClient {
    pub fn new(http: reqwest::Client, pool: Arc<AccountPool>) -> Self {
        Self { http, pool }
    }

    pub async fn stream_completion(
        &self,
        provider: &str,
        req: CompletionRequest,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, WireError>>, WireError> {
        let spec = self
            .pool
            .spec(provider)
            .ok_or_else(|| aether_auth::AuthError::ProviderNotFound(provider.to_string()))?
            .clone();

        let acct_count = self.pool.provider_account_count(provider).max(1);
        let max_attempts = acct_count.saturating_add(4);
        let (endpoint, body) = build_endpoint_and_body(&spec, &req);

        let mut last_resp = None;
        let mut refreshed_401 = false;
        let mut rate_limited = false;
        for attempt in 0..max_attempts {
            let auth = self.pool.acquire(provider).await?;
            let mut builder = self
                .http
                .post(&endpoint)
                .header("content-type", "application/json")
                .header(&auth.header_name, &auth.header_value);

            if spec.wire == WireKind::AnthropicMessages {
                builder = builder.header("anthropic-version", "2023-06-01");
            }
            for (k, v) in &spec.static_headers {
                builder = builder.header(k, v);
            }

            let resp = match builder.json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    if attempt + 1 < max_attempts {
                        tokio::time::sleep(backoff_delay(attempt)).await;
                        continue;
                    }
                    return Err(WireError::Http(e));
                }
            };
            let status = resp.status();
            let code = status.as_u16();
            if code == 401 && !refreshed_401 {
                refreshed_401 = true;
                if self.pool.force_refresh(provider, &auth.account_id).await.is_ok() {
                    continue;
                }
            }
            if code == 429 {
                rate_limited = true;
                let default_wait = if acct_count > 1 { 60 } else { 2 };
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(|s| Duration::from_secs(s.min(3600)))
                    .unwrap_or_else(|| Duration::from_secs(default_wait));
                if acct_count > 1 {
                    self.pool.report_rate_limit(&auth.account_id, retry_after);
                    if attempt + 1 < max_attempts {
                        continue;
                    }
                } else if attempt + 1 < max_attempts {
                    tokio::time::sleep(retry_after.min(Duration::from_secs(30))).await;
                    continue;
                }
                return Err(WireError::RateLimited);
            }
            if is_transient_status(code) && attempt + 1 < max_attempts {
                tokio::time::sleep(backoff_delay(attempt)).await;
                continue;
            }
            if !status.is_success() {
                let bytes = resp.bytes().await.unwrap_or_default();
                let capped = &bytes[..bytes.len().min(65_536)];
                let text = String::from_utf8_lossy(capped).into_owned();
                return Err(WireError::ApiStatus { status: code, body: text });
            }
            last_resp = Some(resp);
            break;
        }

        let resp = last_resp.ok_or(if rate_limited {
            WireError::RateLimited
        } else {
            WireError::StreamClosed
        })?;
        let (tx, rx) = mpsc::channel(64);
        let wire = spec.wire;

        tokio::spawn(async move {
            let mut sse = SseDecoder::new();
            let mut decoder = ProtocolDecoder::for_wire(wire);
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                match chunk_res {
                    Ok(bytes) => {
                        let frames = match sse.push(&bytes) {
                            Ok(f) => f,
                            Err(e) => {
                                let _ = tx.send(Err(e)).await;
                                return;
                            }
                        };
                        for frame in frames {
                            match decoder.decode(&frame) {
                                Ok(events) => {
                                    for ev in events {
                                        if tx.send(Ok(ev)).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = tx.send(Err(e)).await;
                                    return;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(WireError::Http(e))).await;
                        return;
                    }
                }
            }
            match sse.finish() {
                Ok(frames) => {
                    for frame in frames {
                        match decoder.decode(&frame) {
                            Ok(events) => {
                                for ev in events {
                                    let _ = tx.send(Ok(ev)).await;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(Err(e)).await;
                                return;
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
            }
            for ev in decoder.finish() {
                let _ = tx.send(Ok(ev)).await;
            }
            if !decoder.is_complete() {
                let _ = tx.send(Err(WireError::StreamClosed)).await;
            }
        });

        Ok(rx)
    }
}

pub fn build_endpoint_and_body(spec: &ProviderAuthSpec, req: &CompletionRequest) -> (String, serde_json::Value) {
    let base = spec.base_url.trim_end_matches('/');
    match spec.wire {
        WireKind::OpenAiChat => (format!("{base}/chat/completions"), openai_chat::build_body(req)),
        WireKind::OpenAiResponses => (format!("{base}/responses"), openai_responses::build_body(req)),
        WireKind::AnthropicMessages => (format!("{base}/messages"), anthropic::build_body(req)),
        WireKind::GoogleGenAi => {
            let safe_model: String = req
                .model
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect();
            (
                format!("{base}/models/{safe_model}:streamGenerateContent?alt=sse"),
                google::build_body(req),
            )
        }
    }
}

fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 500 | 502 | 503 | 504 | 529)
}

fn backoff_delay(attempt: usize) -> Duration {
    let shift = (attempt as u32).min(4);
    Duration::from_millis(500u64.saturating_mul(1u64 << shift)).min(Duration::from_secs(8))
}
