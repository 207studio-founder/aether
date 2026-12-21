use aether_auth::AuthError;
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

const MAX_PARSED_RETRY_AFTER_SECS: u64 = 3_600;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("auth error: {0}")]
    Auth(#[from] AuthError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid UTF-8 in SSE stream")]
    InvalidUtf8,
    #[error("SSE line or frame exceeded safety limit")]
    FrameTooLarge,
    #[error("provider returned HTTP {status}: {body}")]
    ApiStatus { status: u16, body: String },
    #[error("rate limited across all accounts")]
    RateLimited,
    #[error("stream ended prematurely")]
    StreamClosed,
    #[error("stream idle timeout after {0}s")]
    StreamIdleTimeout(u64),
    #[error("request cancelled")]
    Cancelled,
}

impl WireError {
    pub fn is_context_overflow(&self) -> bool {
        let WireError::ApiStatus { status, body } = self else {
            return false;
        };
        if *status != 400 && *status != 413 {
            return false;
        }
        let lower = body.to_ascii_lowercase();
        lower.contains("context_length_exceeded")
            || lower.contains("maximum context length")
            || lower.contains("prompt is too long")
            || lower.contains("too many tokens")
            || lower.contains("token limit")
            || lower.contains("context window")
    }

    pub fn is_retryable_mid_stream(&self) -> bool {
        match self {
            Self::ApiStatus { status, .. } => {
                !((400..500).contains(status) && *status != 408 && *status != 429)
            }
            Self::RateLimited | Self::StreamClosed | Self::Http(_) | Self::Json(_) => true,
            Self::Cancelled
            | Self::StreamIdleTimeout(_)
            | Self::Auth(_)
            | Self::InvalidUtf8
            | Self::FrameTooLarge => false,
        }
    }

    pub fn is_account_overload_or_rate_limit(&self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::ApiStatus {
                    status: 429 | 503 | 529,
                    ..
                }
        )
    }

    pub fn retry_after(&self) -> Option<Duration> {
        let Self::ApiStatus { body, .. } = self else {
            return None;
        };
        parse_retry_after_from_body(body)
    }
}

pub(crate) fn classify_sse_error_status(v: &Value) -> u16 {
    let err = v
        .get("error")
        .or_else(|| v.pointer("/response/error"))
        .unwrap_or(v);
    let err_type = err
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let err_code = err
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if err_type.contains("service_unavailable")
        || err_type.contains("overloaded")
        || err_code.contains("overloaded")
        || err_code.contains("unavailable")
    {
        503
    } else if err_type.contains("rate_limit") || err_code.contains("rate_limit") {
        429
    } else if err_type.contains("authentication") || err_code.contains("authentication") {
        401
    } else if err_type.contains("permission") || err_code.contains("permission") {
        403
    } else if err_type.contains("server_error")
        || err_type.contains("api_error")
        || err_code.contains("server_error")
        || err_code.contains("internal_error")
    {
        500
    } else {
        400
    }
}

pub(crate) fn parse_retry_after_secs_str(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dur = if let Ok(secs) = trimmed.parse::<u64>() {
        if secs == 0 {
            return None;
        }
        Duration::from_secs(secs)
    } else if let Ok(secs) = trimmed.parse::<f64>() {
        if !secs.is_finite() || secs <= 0.0 {
            return None;
        }
        Duration::from_secs_f64(secs.min(MAX_PARSED_RETRY_AFTER_SECS as f64))
    } else {
        return None;
    };
    Some(clamp_retry_after(dur))
}

pub(crate) fn parse_retry_after_ms_str(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dur = if let Ok(ms) = trimmed.parse::<u64>() {
        if ms == 0 {
            return None;
        }
        Duration::from_millis(ms)
    } else if let Ok(ms) = trimmed.parse::<f64>() {
        if !ms.is_finite() || ms <= 0.0 {
            return None;
        }
        Duration::from_secs_f64((ms / 1000.0).min(MAX_PARSED_RETRY_AFTER_SECS as f64))
    } else {
        return None;
    };
    Some(clamp_retry_after(dur))
}

fn clamp_retry_after(dur: Duration) -> Duration {
    dur.min(Duration::from_secs(MAX_PARSED_RETRY_AFTER_SECS))
}

fn parse_retry_after_value_ms(v: &Value) -> Option<Duration> {
    if let Some(ms) = v.as_u64() {
        return (ms > 0).then(|| clamp_retry_after(Duration::from_millis(ms)));
    }
    if let Some(ms) = v.as_f64() {
        if ms.is_finite() && ms > 0.0 {
            return Some(clamp_retry_after(Duration::from_secs_f64(
                (ms / 1000.0).min(MAX_PARSED_RETRY_AFTER_SECS as f64),
            )));
        }
    }
    v.as_str().and_then(parse_retry_after_ms_str)
}

fn parse_retry_after_value_secs(v: &Value) -> Option<Duration> {
    if let Some(s) = v.as_u64() {
        return (s > 0).then(|| clamp_retry_after(Duration::from_secs(s)));
    }
    if let Some(s) = v.as_f64() {
        if s.is_finite() && s > 0.0 {
            return Some(clamp_retry_after(Duration::from_secs_f64(
                s.min(MAX_PARSED_RETRY_AFTER_SECS as f64),
            )));
        }
    }
    v.as_str().and_then(parse_retry_after_secs_str)
}

fn parse_retry_after_from_map(map: &serde_json::Map<String, Value>) -> Option<Duration> {
    for (k, v) in map {
        let lower = k.to_ascii_lowercase();
        if lower == "retry-after-ms" || lower == "retry_after_ms" || lower == "retryafterms" {
            if let Some(d) = parse_retry_after_value_ms(v) {
                return Some(d);
            }
        }
    }
    for (k, v) in map {
        let lower = k.to_ascii_lowercase();
        if lower == "retry-after" || lower == "retry_after" || lower == "retryafter" {
            if let Some(d) = parse_retry_after_value_secs(v) {
                return Some(d);
            }
        }
    }
    None
}

pub fn parse_retry_after_from_body(body: &str) -> Option<Duration> {
    let v: Value = serde_json::from_str(body).ok()?;
    let candidates = [
        v.pointer("/error/headers"),
        v.pointer("/response/error/headers"),
        v.pointer("/headers"),
        v.pointer("/error"),
        v.pointer("/response/error"),
        Some(&v),
    ];
    for obj in candidates.into_iter().flatten().filter_map(Value::as_object) {
        if let Some(dur) = parse_retry_after_from_map(obj) {
            return Some(dur);
        }
    }
    None
}
