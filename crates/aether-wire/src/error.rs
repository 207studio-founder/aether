use aether_auth::AuthError;
use thiserror::Error;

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
}
