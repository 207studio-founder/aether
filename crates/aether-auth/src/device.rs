use crate::config::ProviderAuthSpec;
use crate::error::AuthError;
use crate::vault::TokenSet;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_DEVICE_EXPIRES_S: u64 = 3600;
const MAX_DEVICE_INTERVAL_S: u64 = 300;

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct DeviceTokenBody {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

pub async fn request_device_code(
    client: &reqwest::Client,
    spec: &ProviderAuthSpec,
) -> Result<DeviceCodeResponse, AuthError> {
    let device_url = spec
        .device_url
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing device_url".into()))?;
    let client_id = spec
        .client_id
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing client_id".into()))?;

    let scope_str = spec.scopes.join(" ");
    let mut form = HashMap::new();
    form.insert("client_id", client_id);
    if !scope_str.is_empty() {
        form.insert("scope", &scope_str);
    }

    let resp = client.post(device_url).form(&form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AuthError::OAuth(format!("device code HTTP {status}: {body}")));
    }
    Ok(resp.json().await?)
}

pub async fn poll_device_token(
    client: &reqwest::Client,
    spec: &ProviderAuthSpec,
    device: &DeviceCodeResponse,
    min_poll_override: Option<Duration>,
) -> Result<TokenSet, AuthError> {
    let token_url = spec
        .token_url
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing token_url".into()))?;
    let client_id = spec
        .client_id
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing client_id".into()))?;

    let bounded_exp = device.expires_in.clamp(1, MAX_DEVICE_EXPIRES_S);
    let now_inst = Instant::now();
    let deadline = now_inst
        .checked_add(Duration::from_secs(bounded_exp))
        .unwrap_or(now_inst);
    let mut interval = min_poll_override.unwrap_or_else(|| {
        Duration::from_secs(device.interval.clamp(1, MAX_DEVICE_INTERVAL_S))
    });

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(AuthError::DeviceTimeout);
        }

        let mut form = HashMap::new();
        form.insert("grant_type", "urn:ietf:params:oauth:grant-type:device_code");
        form.insert("device_code", device.device_code.as_str());
        form.insert("client_id", client_id);

        let rem = deadline.saturating_duration_since(now);
        let resp = tokio::time::timeout(rem, client.post(token_url).form(&form).send())
            .await
            .map_err(|_| AuthError::DeviceTimeout)??;
        let status = resp.status();
        let raw_text = resp.text().await.unwrap_or_default();
        let body: DeviceTokenBody = match serde_json::from_str(&raw_text) {
            Ok(b) => b,
            Err(_) => {
                if status.as_u16() == 429 || status.is_server_error() {
                    let sleep_dur = interval.min(deadline.saturating_duration_since(Instant::now()));
                    if sleep_dur.is_zero() {
                        return Err(AuthError::DeviceTimeout);
                    }
                    tokio::time::sleep(sleep_dur).await;
                    continue;
                }
                return Err(AuthError::OAuth(format!(
                    "device token HTTP {status}: {raw_text}"
                )));
            }
        };

        if status.is_success() {
            if let Some(access_token) = body.access_token {
                let now_epoch = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                return Ok(TokenSet {
                    access_token,
                    refresh_token: body.refresh_token,
                    expires_at_epoch_s: body.expires_in.map(|ttl| now_epoch.saturating_add(ttl)),
                    token_type: body.token_type,
                    scope: body.scope,
                });
            }
        }

        match body.error.as_deref() {
            Some("authorization_pending") => {
                let sleep_dur = interval.min(deadline.saturating_duration_since(Instant::now()));
                if sleep_dur.is_zero() {
                    return Err(AuthError::DeviceTimeout);
                }
                tokio::time::sleep(sleep_dur).await;
            }
            Some("slow_down") => {
                let step = min_poll_override.unwrap_or_else(|| Duration::from_secs(5));
                interval = interval
                    .saturating_add(step)
                    .min(Duration::from_secs(MAX_DEVICE_INTERVAL_S));
                let sleep_dur = interval.min(deadline.saturating_duration_since(Instant::now()));
                if sleep_dur.is_zero() {
                    return Err(AuthError::DeviceTimeout);
                }
                tokio::time::sleep(sleep_dur).await;
            }
            Some("expired_token") => return Err(AuthError::DeviceTimeout),
            Some("access_denied") => return Err(AuthError::DeviceDenied),
            Some(other) => {
                return Err(AuthError::OAuth(format!(
                    "{other}: {}",
                    body.error_description.unwrap_or_default()
                )))
            }
            None => {
                return Err(AuthError::OAuth(format!("unexpected HTTP {status} during device polling")));
            }
        }
    }
}
