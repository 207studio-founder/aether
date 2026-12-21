use crate::anthropic::{self, AnthropicStream};
use crate::error::{parse_retry_after_ms_str, parse_retry_after_secs_str, WireError};
use crate::google::{self, GoogleStream};
use crate::openai_chat::{self, CompletionRequest, OpenAiChatStream, StreamEvent};
use crate::openai_responses::{self, OpenAiResponsesStream};
use crate::sse::SseDecoder;
use aether_auth::{AccountPool, BillingPolicy, ProviderAuthSpec, WireKind};
use futures::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

const MAX_RETRY_WAIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireTimeouts {
    pub stream_idle_timeout: Option<Duration>,
}

impl Default for WireTimeouts {
    fn default() -> Self {
        Self {
            stream_idle_timeout: Some(Duration::from_secs(300)),
        }
    }
}

pub struct WireClient {
    http: reqwest::Client,
    pool: Arc<AccountPool>,
    timeouts: WireTimeouts,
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
        Self::with_timeouts(http, pool, WireTimeouts::default())
    }

    pub fn with_timeouts(
        http: reqwest::Client,
        pool: Arc<AccountPool>,
        timeouts: WireTimeouts,
    ) -> Self {
        Self {
            http,
            pool,
            timeouts,
        }
    }

    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.timeouts.stream_idle_timeout
    }

    pub fn account_count_for_billing(&self, provider: &str, billing: BillingPolicy) -> usize {
        self.pool
            .provider_account_count_for_billing(provider, billing)
    }

    pub fn healthy_account_count_for_billing(
        &self,
        provider: &str,
        billing: BillingPolicy,
    ) -> usize {
        self.pool
            .healthy_account_count_for_billing(provider, billing)
    }

    pub fn min_cooldown_remaining_for_billing(
        &self,
        provider: &str,
        billing: BillingPolicy,
    ) -> Option<Duration> {
        self.pool
            .min_cooldown_remaining_for_billing(provider, billing)
    }

    pub async fn stream_completion(
        &self,
        provider: &str,
        req: CompletionRequest,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, WireError>>, WireError> {
        self.stream_completion_with_options(provider, req, None, None)
            .await
    }

    pub async fn stream_completion_with_options(
        &self,
        provider: &str,
        req: CompletionRequest,
        stream_idle_override: Option<Option<Duration>>,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, WireError>>, WireError> {
        self.stream_completion_with_billing(
            provider,
            req,
            aether_auth::BillingPolicy::StrictIsolated,
            stream_idle_override,
            cancel,
        )
        .await
    }

    pub async fn stream_completion_with_billing(
        &self,
        provider: &str,
        req: CompletionRequest,
        billing: aether_auth::BillingPolicy,
        stream_idle_override: Option<Option<Duration>>,
        mut cancel: Option<watch::Receiver<bool>>,
    ) -> Result<mpsc::Receiver<Result<StreamEvent, WireError>>, WireError> {
        if is_cancelled(&cancel) {
            return Err(WireError::Cancelled);
        }

        let spec = self
            .pool
            .spec(provider)
            .ok_or_else(|| aether_auth::AuthError::ProviderNotFound(provider.to_string()))?
            .clone();

        let acct_count = self
            .pool
            .provider_account_count_for_billing(provider, billing)
            .max(1);
        let max_attempts = acct_count.saturating_add(4);
        let effective_idle = stream_idle_override.unwrap_or(self.timeouts.stream_idle_timeout);
        let (endpoint, body) = build_endpoint_and_body(&spec, &req);

        let mut last_resp = None;
        let mut refreshed_401 = false;
        let mut rate_limited = false;
        for attempt in 0..max_attempts {
            if is_cancelled(&cancel) {
                return Err(WireError::Cancelled);
            }
            let auth = tokio::select! {
                _ = wait_cancelled(&mut cancel) => return Err(WireError::Cancelled),
                res = self.pool.acquire_with_billing(provider, billing) => res?,
            };
            let mut builder = self
                .http
                .post(&endpoint)
                .header("content-type", "application/json")
                .header(&auth.header_name, &auth.header_value);

            if spec.wire == WireKind::AnthropicMessages {
                builder = builder.header("anthropic-version", "2023-06-01");
            }
            if spec.wire == WireKind::OpenAiResponses {
                if let Some(key) = &req.prompt_cache_key {
                    builder = builder.header("session_id", key);
                }
            }
            for (k, v) in &spec.static_headers {
                builder = builder.header(k, v);
            }

            let send_res = await_with_idle_and_cancel(
                builder.json(&body).send(),
                effective_idle,
                &mut cancel,
            )
            .await?;
            let resp = match send_res {
                Ok(r) => r,
                Err(e) => {
                    if attempt + 1 < max_attempts {
                        if sleep_or_cancel(backoff_delay(attempt), &mut cancel).await {
                            return Err(WireError::Cancelled);
                        }
                        continue;
                    }
                    return Err(WireError::Http(e));
                }
            };
            let status = resp.status();
            let code = status.as_u16();
            if code == 401 && !refreshed_401 {
                refreshed_401 = true;
                let refreshed = tokio::select! {
                    _ = wait_cancelled(&mut cancel) => return Err(WireError::Cancelled),
                    res = self.pool.force_refresh(provider, &auth.account_id) => res.is_ok(),
                };
                if refreshed {
                    continue;
                }
            }
            if code == 429 {
                rate_limited = true;
                let header_retry_after = parse_retry_after_headers(resp.headers());
                if acct_count > 1 {
                    let cd = header_retry_after.unwrap_or_else(|| Duration::from_secs(60));
                    self.pool.report_rate_limit(&auth.account_id, cd);
                    if attempt + 1 < max_attempts {
                        if self.pool.healthy_account_count_for_billing(provider, billing) > 0 {
                            continue;
                        }
                        if let Some(wait) = self
                            .pool
                            .min_cooldown_remaining_for_billing(provider, billing)
                            .filter(|w| *w <= MAX_RETRY_WAIT)
                        {
                            if sleep_or_cancel(
                                wait.saturating_add(Duration::from_millis(50)),
                                &mut cancel,
                            )
                            .await
                            {
                                return Err(WireError::Cancelled);
                            }
                            continue;
                        }
                    }
                } else if attempt + 1 < max_attempts {
                    let wait = header_retry_after
                        .unwrap_or_else(|| Duration::from_secs(2))
                        .min(MAX_RETRY_WAIT);
                    if sleep_or_cancel(wait, &mut cancel).await {
                        return Err(WireError::Cancelled);
                    }
                    continue;
                }
                return Err(WireError::RateLimited);
            }
            if is_transient_status(code) && attempt + 1 < max_attempts {
                let header_retry_after = parse_retry_after_headers(resp.headers());
                if acct_count > 1 && matches!(code, 503 | 529) {
                    let cd = header_retry_after.unwrap_or_else(|| Duration::from_secs(15));
                    self.pool.report_rate_limit(&auth.account_id, cd);
                    if self.pool.healthy_account_count_for_billing(provider, billing) > 0 {
                        continue;
                    }
                    if let Some(wait) = self
                        .pool
                        .min_cooldown_remaining_for_billing(provider, billing)
                        .filter(|w| *w <= MAX_RETRY_WAIT)
                    {
                        if sleep_or_cancel(
                            wait.saturating_add(Duration::from_millis(50)),
                            &mut cancel,
                        )
                        .await
                        {
                            return Err(WireError::Cancelled);
                        }
                        continue;
                    }
                } else {
                    let wait = header_retry_after
                        .map(|d| d.min(MAX_RETRY_WAIT))
                        .unwrap_or_else(|| backoff_delay(attempt));
                    if sleep_or_cancel(wait, &mut cancel).await {
                        return Err(WireError::Cancelled);
                    }
                    continue;
                }
            }
            if !status.is_success() {
                let bytes = await_with_idle_and_cancel(
                    resp.bytes(),
                    effective_idle,
                    &mut cancel,
                )
                .await?
                .unwrap_or_default();
                let capped = &bytes[..bytes.len().min(65_536)];
                let text = String::from_utf8_lossy(capped).into_owned();
                return Err(WireError::ApiStatus { status: code, body: text });
            }
            last_resp = Some((resp, auth.account_id));
            break;
        }

        let (resp, account_id) = last_resp.ok_or(if rate_limited {
            WireError::RateLimited
        } else {
            WireError::StreamClosed
        })?;
        let (tx, rx) = mpsc::channel(64);
        let wire = spec.wire;
        let pool_for_stream = Arc::clone(&self.pool);

        tokio::spawn(async move {
            let mut sse = SseDecoder::new();
            let mut decoder = ProtocolDecoder::for_wire(wire);
            let mut stream = resp.bytes_stream();
            let mut task_cancel = cancel;
            loop {
                let next_chunk = tokio::select! {
                    _ = wait_cancelled(&mut task_cancel) => {
                        let _ = tx.send(Err(WireError::Cancelled)).await;
                        return;
                    }
                    res = next_with_idle_timeout(&mut stream, effective_idle) => res,
                };
                let Some(chunk_res) = (match next_chunk {
                    Ok(item) => item,
                    Err(idle_s) => {
                        let _ = tx.send(Err(WireError::StreamIdleTimeout(idle_s))).await;
                        return;
                    }
                }) else {
                    break;
                };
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
                                    if decoder.is_complete() {
                                        return;
                                    }
                                }
                                Err(e) => {
                                    record_stream_account_cooldown(
                                        &pool_for_stream,
                                        &account_id,
                                        acct_count,
                                        &e,
                                    );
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
                                record_stream_account_cooldown(
                                    &pool_for_stream,
                                    &account_id,
                                    acct_count,
                                    &e,
                                );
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

fn parse_retry_after_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|h| h.to_str().ok())
        .and_then(parse_retry_after_ms_str)
    {
        return Some(ms);
    }
    headers
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .and_then(parse_retry_after_secs_str)
}

fn record_stream_account_cooldown(
    pool: &AccountPool,
    account_id: &str,
    acct_count: usize,
    err: &WireError,
) {
    if acct_count <= 1 || !err.is_account_overload_or_rate_limit() {
        return;
    }
    let default_cd = match err {
        WireError::RateLimited | WireError::ApiStatus { status: 429, .. } => {
            Duration::from_secs(60)
        }
        _ => Duration::from_secs(15),
    };
    let cd = err.retry_after().unwrap_or(default_cd);
    pool.report_rate_limit(account_id, cd);
}

fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 500 | 502 | 503 | 504 | 529)
}

fn backoff_delay(attempt: usize) -> Duration {
    let shift = (attempt as u32).min(4);
    Duration::from_millis(500u64.saturating_mul(1u64 << shift)).min(Duration::from_secs(8))
}

fn is_cancelled(cancel: &Option<watch::Receiver<bool>>) -> bool {
    cancel.as_ref().is_some_and(|rx| *rx.borrow())
}

async fn wait_cancelled(cancel: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = cancel.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn sleep_or_cancel(dur: Duration, cancel: &mut Option<watch::Receiver<bool>>) -> bool {
    tokio::select! {
        _ = wait_cancelled(cancel) => true,
        _ = tokio::time::sleep(dur) => false,
    }
}

async fn await_with_idle_and_cancel<F, T>(
    fut: F,
    idle_timeout: Option<Duration>,
    cancel: &mut Option<watch::Receiver<bool>>,
) -> Result<T, WireError>
where
    F: std::future::Future<Output = T>,
{
    match idle_timeout {
        Some(dur) => tokio::select! {
            _ = wait_cancelled(cancel) => Err(WireError::Cancelled),
            res = tokio::time::timeout(dur, fut) => res.map_err(|_| WireError::StreamIdleTimeout(dur.as_secs().max(1))),
        },
        None => tokio::select! {
            _ = wait_cancelled(cancel) => Err(WireError::Cancelled),
            res = fut => Ok(res),
        },
    }
}

async fn next_with_idle_timeout<S, T>(
    stream: &mut S,
    idle_timeout: Option<Duration>,
) -> Result<Option<T>, u64>
where
    S: futures::Stream<Item = T> + Unpin,
{
    match idle_timeout {
        Some(dur) => tokio::time::timeout(dur, stream.next())
            .await
            .map_err(|_| dur.as_secs().max(1)),
        None => Ok(stream.next().await),
    }
}
