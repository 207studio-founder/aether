use crate::config::ProviderAuthSpec;
use crate::error::AuthError;
use crate::vault::TokenSet;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

const MAX_CALLBACK_REQ_BYTES: usize = 16 * 1024;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct PkcePair {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackResult {
    pub code: String,
    pub issued_client_id: Option<String>,
}

impl PkcePair {
    pub fn generate() -> Self {
        let mut verifier_bytes = [0u8; 32];
        OsRng.fill_bytes(&mut verifier_bytes);
        let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

        let digest = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(digest);

        let mut state_bytes = [0u8; 16];
        OsRng.fill_bytes(&mut state_bytes);
        let state = URL_SAFE_NO_PAD.encode(state_bytes);

        let mut nonce_bytes = [0u8; 16];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = URL_SAFE_NO_PAD.encode(nonce_bytes);

        Self {
            code_verifier,
            code_challenge,
            state,
            nonce,
        }
    }

    pub fn from_verifier_for_test(code_verifier: &str, state: &str) -> Self {
        let digest = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(digest);
        Self {
            code_verifier: code_verifier.to_string(),
            code_challenge,
            state: state.to_string(),
            nonce: "test-nonce".to_string(),
        }
    }
}

pub fn build_auth_http_client() -> Result<reqwest::Client, AuthError> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

pub fn build_authorize_url(
    spec: &ProviderAuthSpec,
    pkce: &PkcePair,
    redirect_uri: &str,
    host_id: Option<&str>,
) -> Result<Url, AuthError> {
    let base = spec
        .auth_url
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing auth_url for PKCE".into()))?;
    let mut url = Url::parse(base)?;
    if spec.id == "openrouter" {
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("callback_url", redirect_uri);
            qp.append_pair("code_challenge", &pkce.code_challenge);
            qp.append_pair("code_challenge_method", "S256");
        }
        return Ok(url);
    }

    let client_id = spec
        .client_id
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing client_id for PKCE".into()))?;

    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("response_type", "code");
        qp.append_pair("client_id", client_id);
        qp.append_pair("redirect_uri", redirect_uri);
        qp.append_pair("code_challenge", &pkce.code_challenge);
        qp.append_pair("code_challenge_method", "S256");
        qp.append_pair("state", &pkce.state);
        qp.append_pair("nonce", &pkce.nonce);
        if client_id == "dynamic_agent_client" {
            qp.append_pair("agent_name_hint", "Aether");
            if let Some(hid) = host_id {
                qp.append_pair("ext_agent_host_id", hid);
            }
        }
        if !spec.scopes.is_empty() {
            qp.append_pair("scope", &spec.scopes.join(" "));
        }
        for (k, v) in &spec.extra_params {
            qp.append_pair(k, v);
        }
    }
    Ok(url)
}

pub struct LoopbackServer {
    listener: TcpListener,
    expected_path: String,
    pub redirect_uri: String,
}

impl LoopbackServer {
    pub async fn bind(path: &str) -> Result<Self, AuthError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let clean_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let redirect_uri = format!("http://127.0.0.1:{port}{clean_path}");
        Ok(Self {
            listener,
            expected_path: clean_path,
            redirect_uri,
        })
    }

    pub async fn wait_for_code(self, expected_state: &str) -> Result<CallbackResult, AuthError> {
        self.wait_for_code_with_timeout(expected_state, CALLBACK_TIMEOUT)
            .await
    }

    pub async fn wait_for_code_with_timeout(
        self,
        expected_state: &str,
        overall_timeout: Duration,
    ) -> Result<CallbackResult, AuthError> {
        let fut = async {
            loop {
                let (mut stream, _) = self.listener.accept().await?;
                let mut buf = Vec::with_capacity(2048);
                let mut chunk = [0u8; 1024];
                let read_res = tokio::time::timeout(SOCKET_READ_TIMEOUT, async {
                    loop {
                        let n = stream.read(&mut chunk).await?;
                        if n == 0 {
                            break;
                        }
                        if buf.len() + n > MAX_CALLBACK_REQ_BYTES {
                            return Err(AuthError::OAuth("callback request too large".into()));
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Ok(())
                })
                .await;

                match read_res {
                    Err(_) => {
                        let _ = stream.shutdown().await;
                        continue;
                    }
                    Ok(Err(e)) => return Err(e),
                    Ok(Ok(())) => {}
                }

                let req = String::from_utf8_lossy(&buf);
                let first_line = req.lines().next().unwrap_or_default();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let target = parts.next().unwrap_or_default();
                if method != "GET" || target.is_empty() {
                    let _ = send_http_text(&mut stream, "400 Bad Request", "Bad request").await;
                    continue;
                }

                let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                    let _ = send_http_text(&mut stream, "400 Bad Request", "Invalid URL").await;
                    continue;
                };

                if parsed.path() != self.expected_path {
                    let _ = send_http_text(&mut stream, "404 Not Found", "Not found").await;
                    continue;
                }

                let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

                if !expected_state.is_empty() {
                    let got_state = params.get("state").map(String::as_str).unwrap_or("");
                    if !constant_time_eq(got_state.as_bytes(), expected_state.as_bytes()) {
                        let _ = send_http_text(&mut stream, "400 Bad Request", "State mismatch").await;
                        continue;
                    }
                }

                if let Some(err) = params.get("error") {
                    let safe_err = html_escape(err);
                    let desc = params.get("error_description").map(String::as_str).unwrap_or("");
                    let safe_desc = html_escape(desc);
                    let body = format!(
                        "<html><body><h3>Aether auth error: {safe_err}</h3><p>{safe_desc}</p></body></html>"
                    );
                    let _ = send_http_html(&mut stream, "400 Bad Request", &body).await;
                    return Err(AuthError::OAuth(if desc.is_empty() {
                        err.clone()
                    } else {
                        format!("{err}: {desc}")
                    }));
                }

                let Some(code) = params.get("code").cloned() else {
                    let _ = send_http_text(&mut stream, "400 Bad Request", "Missing code").await;
                    continue;
                };

                let issued_client_id = params.get("client_id").cloned();

                let body = "<html><body><h3>Authorization received by Aether. Check your terminal for completion.</h3></body></html>";
                let _ = send_http_html(&mut stream, "200 OK", body).await;
                return Ok(CallbackResult {
                    code,
                    issued_client_id,
                });
            }
        };

        tokio::time::timeout(overall_timeout, fut)
            .await
            .map_err(|_| AuthError::OAuth("OAuth loopback callback timed out".into()))?
    }
}

async fn send_http_text(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await
}

async fn send_http_html(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await
}

#[derive(Debug, Deserialize)]
pub(crate) struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterKeyResponse {
    key: String,
}

pub async fn exchange_code(
    client: &reqwest::Client,
    spec: &ProviderAuthSpec,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    client_id_override: Option<&str>,
) -> Result<TokenSet, AuthError> {
    let token_url = spec
        .token_url
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing token_url".into()))?;

    if spec.id == "openrouter" {
        let payload = serde_json::json!({
            "code": code,
            "code_verifier": code_verifier,
            "code_challenge_method": "S256"
        });
        let resp = client.post(token_url).json(&payload).send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AuthError::OAuth(format!(
                "openrouter exchange HTTP {status}: {body}"
            )));
        }
        let parsed: OpenRouterKeyResponse = resp.json().await?;
        return Ok(TokenSet {
            access_token: parsed.key,
            refresh_token: None,
            expires_at_epoch_s: None,
            token_type: Some("Bearer".into()),
            scope: None,
        });
    }

    let client_id = client_id_override
        .or(spec.client_id.as_deref())
        .ok_or_else(|| AuthError::InvalidConfig("missing client_id".into()))?;
    if client_id == "dynamic_agent_client" {
        return Err(AuthError::OAuth(
            "dynamic_agent_client registration requires issued client_id from callback".into(),
        ));
    }

    let mut form = HashMap::new();
    form.insert("grant_type", "authorization_code");
    form.insert("code", code);
    form.insert("redirect_uri", redirect_uri);
    form.insert("client_id", client_id);
    form.insert("code_verifier", code_verifier);
    if let Some(resource) = spec.extra_params.get("resource") {
        form.insert("resource", resource.as_str());
    }

    let resp = client.post(token_url).form(&form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let cid_prefix: String = client_id.chars().take(8).collect();
        let has_resource = spec.extra_params.contains_key("resource");
        return Err(AuthError::OAuth(format!(
            "token exchange HTTP {status} (client_id_prefix={cid_prefix}, has_resource={has_resource}, redirect_uri={redirect_uri}): {body}"
        )));
    }
    let parsed: TokenEndpointResponse = resp.json().await?;
    Ok(token_from_response(parsed))
}

pub async fn refresh_oauth_token(
    client: &reqwest::Client,
    spec: &ProviderAuthSpec,
    refresh_token: &str,
    client_id_override: Option<&str>,
) -> Result<TokenSet, AuthError> {
    let token_url = spec
        .token_url
        .as_deref()
        .ok_or_else(|| AuthError::InvalidConfig("missing token_url".into()))?;
    let client_id = client_id_override
        .or(spec.client_id.as_deref())
        .ok_or_else(|| AuthError::InvalidConfig("missing client_id".into()))?;
    if client_id == "dynamic_agent_client" {
        return Err(AuthError::OAuth(
            "missing issued oauth_client_id for token refresh".into(),
        ));
    }

    let mut form = HashMap::new();
    form.insert("grant_type", "refresh_token");
    form.insert("refresh_token", refresh_token);
    form.insert("client_id", client_id);
    if let Some(resource) = spec.extra_params.get("resource") {
        form.insert("resource", resource.as_str());
    }

    let resp = client.post(token_url).form(&form).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(AuthError::OAuth(format!("token refresh HTTP {status}: {body}")));
    }
    let mut parsed: TokenEndpointResponse = resp.json().await?;
    if parsed.refresh_token.is_none() {
        parsed.refresh_token = Some(refresh_token.to_string());
    }
    Ok(token_from_response(parsed))
}

pub(crate) fn token_from_response(resp: TokenEndpointResponse) -> TokenSet {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let expires_at_epoch_s = resp.expires_in.map(|ttl| now.saturating_add(ttl));
    TokenSet {
        access_token: resp.access_token,
        refresh_token: resp.refresh_token,
        expires_at_epoch_s,
        token_type: resp.token_type,
        scope: resp.scope,
    }
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
