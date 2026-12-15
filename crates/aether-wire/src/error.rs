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
}
