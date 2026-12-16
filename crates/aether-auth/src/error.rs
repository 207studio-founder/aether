use thiserror::Error;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("url parse error: {0}")]
    Url(#[from] url::ParseError),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("provider not configured: {0}")]
    ProviderNotFound(String),
    #[error("no healthy account available for provider {0}")]
    NoAccountAvailable(String),
    #[error("provider {0} mixes subscription (OAuth) and metered (API key) accounts; specify billing_mode ('subscription' or 'metered') to prevent unintended billing")]
    MixedBillingPool(String),
    #[error("oauth error: {0}")]
    OAuth(String),
    #[error("oauth state mismatch")]
    StateMismatch,
    #[error("device flow timed out")]
    DeviceTimeout,
    #[error("device flow denied")]
    DeviceDenied,
    #[error("external credential command failed: {0}")]
    ExternalCmd(String),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}
