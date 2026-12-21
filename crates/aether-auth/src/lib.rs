pub mod config;
pub mod device;
pub mod error;
pub mod pkce;
pub mod pool;
pub mod vault;

pub use config::{AuthMethod, BillingClass, BillingPolicy, ProviderAuthSpec, WireKind};
pub use device::{poll_device_token, request_device_code, DeviceCodeResponse};
pub use error::AuthError;
pub use pkce::{
    build_auth_http_client, build_authorize_url, exchange_code, refresh_oauth_token,
    CallbackResult, LoopbackServer, PkcePair,
};
pub use pool::{AccountPool, AccountStatus, AcquiredAuth};
pub use vault::{AccountRecord, CredentialVault, TokenSet};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn pkce_s256_vector_matches_rfc7636() {
        let pair = PkcePair::from_verifier_for_test(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            "state-xyz",
        );
        assert_eq!(pair.code_challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[tokio::test]
    async fn loopback_pkce_and_exchange_succeeds() {
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = token_listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = token_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("code_verifier="));
            assert!(req.contains("code=auth-code-123"));
            let body = r#"{"access_token":"acc-pkce","refresh_token":"ref-pkce","expires_in":3600,"token_type":"Bearer"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let server = LoopbackServer::bind("/callback").await.unwrap();
        let redirect_uri = server.redirect_uri.clone();
        let pkce = PkcePair::generate();
        let state = pkce.state.clone();

        let mut spec = ProviderAuthSpec::builtin_registry().remove("google").unwrap();
        spec.auth_url = Some("https://auth.example.test/authorize".into());
        spec.token_url = Some(format!("http://{token_addr}/token"));
        spec.client_id = Some("test-client".into());

        let auth_url = build_authorize_url(&spec, &pkce, &redirect_uri, None).unwrap();
        assert!(auth_url.as_str().contains("code_challenge_method=S256"));

        let cb_url = format!("{redirect_uri}?code=auth-code-123&state={state}");
        let client = reqwest::Client::new();
        let cb_fut = tokio::spawn({
            let client = client.clone();
            async move { client.get(&cb_url).send().await.unwrap() }
        });

        let cb = server.wait_for_code(&state).await.unwrap();
        assert_eq!(cb.code, "auth-code-123");
        let cb_resp = cb_fut.await.unwrap();
        assert!(cb_resp.status().is_success());

        let tokens = exchange_code(&client, &spec, &cb.code, &pkce.code_verifier, &redirect_uri, None)
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "acc-pkce");
        assert_eq!(tokens.refresh_token.as_deref(), Some("ref-pkce"));
    }

    #[tokio::test]
    async fn device_flow_handles_pending_and_slow_down() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = step.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let cur = step_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let (status, body) = match cur {
                    0 => (
                        "200 OK",
                        r#"{"device_code":"dev-1","user_code":"ABCD-EFGH","verification_uri":"https://example.test/dev","expires_in":30,"interval":1}"#,
                    ),
                    1 => ("400 Bad Request", r#"{"error":"authorization_pending"}"#),
                    2 => ("400 Bad Request", r#"{"error":"slow_down"}"#),
                    _ => (
                        "200 OK",
                        r#"{"access_token":"dev-access","refresh_token":"dev-ref","expires_in":3600}"#,
                    ),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                if cur >= 3 {
                    break;
                }
            }
        });

        let mut spec = ProviderAuthSpec::builtin_registry().remove("google").unwrap();
        spec.device_url = Some(format!("http://{addr}/device"));
        spec.token_url = Some(format!("http://{addr}/token"));
        spec.client_id = Some("cid".into());

        let client = reqwest::Client::new();
        let dev = request_device_code(&client, &spec).await.unwrap();
        assert_eq!(dev.user_code, "ABCD-EFGH");

        let tokens = poll_device_token(&client, &spec, &dev, Some(Duration::from_millis(20)))
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "dev-access");
        assert_eq!(step.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn vault_encrypts_atomically_with_owner_only_permissions() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "acct-1".into(),
                provider: "openai".into(),
                label: "work".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "secret-token-xyz".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let raw = std::fs::read_to_string(dir.path().join("vault.enc.json")).unwrap();
        assert!(!raw.contains("secret-token-xyz"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("vault.enc.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let key_mode = std::fs::metadata(dir.path().join("vault.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
        }

        let loaded = vault.load_accounts().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].token.as_ref().unwrap().access_token, "secret-token-xyz");
    }

    #[tokio::test]
    async fn single_flight_refresh_deduplicates_concurrent_callers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let counter = refresh_calls.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                let body = r#"{"access_token":"fresh-tok","refresh_token":"ref-2","expires_in":3600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        vault
            .upsert_account(AccountRecord {
                id: "oauth-1".into(),
                provider: "google".into(),
                label: "personal".into(),
                method: AuthMethod::OAuthPkce,
                token: Some(TokenSet {
                    access_token: "stale-tok".into(),
                    refresh_token: Some("ref-1".into()),
                    expires_at_epoch_s: Some(now.saturating_sub(10)),
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let mut specs = ProviderAuthSpec::builtin_registry();
        let g = specs.get_mut("google").unwrap();
        g.token_url = Some(format!("http://{addr}/token"));
        g.client_id = Some("cid".into());

        let pool = Arc::new(AccountPool::load(vault, specs, reqwest::Client::new()).unwrap());

        let mut handles = Vec::new();
        for _ in 0..10 {
            let p = pool.clone();
            handles.push(tokio::spawn(async move { p.acquire("google").await.unwrap() }));
        }
        for h in handles {
            let auth = h.await.unwrap();
            assert_eq!(auth.token, "fresh-tok");
        }
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pool_rotates_away_from_rate_limited_account() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        for (id, tok) in [("a1", "tok-1"), ("a2", "tok-2")] {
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
        let specs = ProviderAuthSpec::builtin_registry();
        let pool = AccountPool::load(vault, specs, reqwest::Client::new()).unwrap();

        let first = pool.acquire("openai").await.unwrap();
        assert_eq!(
            pool.healthy_account_count_for_billing("openai", BillingPolicy::StrictIsolated),
            2
        );
        assert_eq!(
            pool.min_cooldown_remaining_for_billing("openai", BillingPolicy::StrictIsolated),
            Some(Duration::ZERO)
        );
        pool.report_rate_limit(&first.account_id, Duration::from_secs(60));
        assert_eq!(
            pool.healthy_account_count_for_billing("openai", BillingPolicy::StrictIsolated),
            1
        );
        let second = pool.acquire("openai").await.unwrap();
        assert_ne!(first.account_id, second.account_id);
        let third = pool.acquire("openai").await.unwrap();
        assert_eq!(third.account_id, second.account_id);

        pool.report_rate_limit(&second.account_id, Duration::from_secs(12));
        assert_eq!(
            pool.healthy_account_count_for_billing("openai", BillingPolicy::StrictIsolated),
            0
        );
        let min_cd = pool
            .min_cooldown_remaining_for_billing("openai", BillingPolicy::StrictIsolated)
            .unwrap();
        assert!(min_cd > Duration::ZERO && min_cd <= Duration::from_secs(12));

        pool.report_rate_limit(&second.account_id, Duration::from_secs(u64::MAX));
        assert!(matches!(
            pool.acquire("openai").await,
            Err(AuthError::NoAccountAvailable(_))
        ));
    }

    #[test]
    fn vault_rejects_corrupt_nonce_without_panic_and_missing_key() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "k1".into(),
                provider: "openai".into(),
                label: "k1".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "tok-secret".into(),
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

        let dbg = format!("{:?}", vault.load_accounts().unwrap());
        assert!(!dbg.contains("tok-secret"));

        std::fs::write(
            dir.path().join("vault.enc.json"),
            r#"{"version":1,"nonce_b64":"","ciphertext_b64":""}"#,
        )
        .unwrap();
        assert!(matches!(vault.load_accounts(), Err(AuthError::Crypto(_))));

        std::fs::remove_file(dir.path().join("vault.key")).unwrap();
        assert!(matches!(vault.load_accounts(), Err(AuthError::Crypto(_))));
    }

    #[tokio::test]
    async fn loopback_ignores_non_callback_probe_and_times_out() {
        let server = LoopbackServer::bind("/callback").await.unwrap();
        let uri = server.redirect_uri.clone();
        let base_port_url = uri.strip_suffix("/callback").unwrap().to_string();

        tokio::spawn(async move {
            let c = reqwest::Client::new();
            let r1 = c.get(format!("{base_port_url}/favicon.ico")).send().await.unwrap();
            assert_eq!(r1.status().as_u16(), 404);
            let r2 = c
                .get(format!("{uri}?code=ok-code&state=good-state"))
                .send()
                .await
                .unwrap();
            assert!(r2.status().is_success());
        });

        let code = server
            .wait_for_code_with_timeout("good-state", Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(code.code, "ok-code");

        let timeout_srv = LoopbackServer::bind("/callback").await.unwrap();
        let res = timeout_srv
            .wait_for_code_with_timeout("s", Duration::from_millis(40))
            .await;
        assert!(matches!(res, Err(AuthError::OAuth(_))));
    }

    #[tokio::test]
    async fn openai_dynamic_agent_client_flow_captures_issued_client_id() {
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = token_listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = token_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.contains("client_id=oaiapp_test123"));
            assert!(!req.contains("client_id=dynamic_agent_client"));
            assert!(req.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
            let body = r#"{"access_token":"acc-oai","refresh_token":"ref-oai","expires_in":3600,"token_type":"Bearer"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        let host_id = vault.load_or_create_host_id().unwrap();
        assert!(host_id.starts_with("urn:uuid:"));
        assert_eq!(vault.load_or_create_host_id().unwrap(), host_id);

        let mut spec = ProviderAuthSpec::builtin_registry().remove("openai").unwrap();
        spec.token_url = Some(format!("http://{token_addr}/oauth/token"));
        let server = LoopbackServer::bind("/callback").await.unwrap();
        let redirect_uri = server.redirect_uri.clone();
        let pkce = PkcePair::generate();
        let state = pkce.state.clone();

        let url = build_authorize_url(&spec, &pkce, &redirect_uri, Some(&host_id)).unwrap();
        let url_s = url.as_str();
        assert!(url_s.contains("client_id=dynamic_agent_client"));
        assert!(url_s.contains("agent_name_hint=Aether"));
        assert!(url_s.contains("ext_agent_host_id="));
        assert!(url_s.contains("chatgpt.tokens.use.direct"));
        assert!(url_s.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));

        let cb_url = format!("{redirect_uri}?code=oai-code-99&state={state}&client_id=oaiapp_test123");
        let client = reqwest::Client::new();
        tokio::spawn({
            let client = client.clone();
            async move { client.get(&cb_url).send().await.unwrap() }
        });

        let cb = server.wait_for_code(&state).await.unwrap();
        assert_eq!(cb.code, "oai-code-99");
        assert_eq!(cb.issued_client_id.as_deref(), Some("oaiapp_test123"));

        let tokens = exchange_code(
            &client,
            &spec,
            &cb.code,
            &pkce.code_verifier,
            &redirect_uri,
            cb.issued_client_id.as_deref(),
        )
        .await
        .unwrap();
        assert_eq!(tokens.access_token, "acc-oai");
    }

    #[tokio::test]
    async fn force_refresh_updates_unexpired_oauth_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"access_token":"forced-fresh-tok","refresh_token":"ref-new","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        vault
            .upsert_account(AccountRecord {
                id: "oauth-1".into(),
                provider: "google".into(),
                label: "personal".into(),
                method: AuthMethod::OAuthPkce,
                token: Some(TokenSet {
                    access_token: "still-unexpired-tok".into(),
                    refresh_token: Some("ref-old".into()),
                    expires_at_epoch_s: Some(now.saturating_add(3600)),
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let mut specs = ProviderAuthSpec::builtin_registry();
        let g = specs.get_mut("google").unwrap();
        g.token_url = Some(format!("http://{addr}/token"));
        g.client_id = Some("cid".into());

        let pool = AccountPool::load(vault, specs, reqwest::Client::new()).unwrap();
        let refreshed = pool.force_refresh("google", "oauth-1").await.unwrap();
        assert_eq!(refreshed.token, "forced-fresh-tok");
        let after = pool.acquire("google").await.unwrap();
        assert_eq!(after.token, "forced-fresh-tok");
        assert_eq!(after.header_name, "authorization");
        assert_eq!(after.header_value, "Bearer forced-fresh-tok");
    }

    #[tokio::test]
    async fn google_api_key_uses_x_goog_api_key_while_oauth_uses_bearer() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "google-key-1".into(),
                provider: "google".into(),
                label: "api-key".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "AIzaTestKey123".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let specs = ProviderAuthSpec::builtin_registry();
        let pool = AccountPool::load(vault, specs, reqwest::Client::new()).unwrap();
        let auth = pool.acquire("google").await.unwrap();
        assert_eq!(auth.header_name, "x-goog-api-key");
        assert_eq!(auth.header_value, "AIzaTestKey123");
        assert_eq!(auth.billing_class, BillingClass::Metered);
    }

    #[tokio::test]
    async fn billing_isolation_blocks_mixed_pool_and_prevents_metered_fallback() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        vault
            .upsert_account(AccountRecord {
                id: "openai-sub-1".into(),
                provider: "openai".into(),
                label: "chatgpt-sub".into(),
                method: AuthMethod::OAuthPkce,
                token: Some(TokenSet {
                    access_token: "sub-tok-1".into(),
                    refresh_token: Some("sub-ref-1".into()),
                    expires_at_epoch_s: Some(now + 3600),
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: Some("dynamic_agent_client".into()),
            })
            .unwrap();
        vault
            .upsert_account(AccountRecord {
                id: "openai-key-1".into(),
                provider: "openai".into(),
                label: "metered-api".into(),
                method: AuthMethod::ApiKey,
                token: Some(TokenSet {
                    access_token: "sk-metered-1".into(),
                    refresh_token: None,
                    expires_at_epoch_s: None,
                    token_type: Some("Bearer".into()),
                    scope: None,
                }),
                external_cmd: None,
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();

        let specs = ProviderAuthSpec::builtin_registry();
        let pool = AccountPool::load(vault, specs, reqwest::Client::new()).unwrap();

        assert!(matches!(
            pool.acquire("openai").await,
            Err(AuthError::MixedBillingPool(ref p)) if p == "openai"
        ));
        assert_eq!(
            pool.provider_account_count_for_billing("openai", BillingPolicy::StrictIsolated),
            0
        );
        assert_eq!(
            pool.provider_account_count_for_billing("openai", BillingPolicy::SubscriptionOnly),
            1
        );
        assert_eq!(
            pool.provider_account_count_for_billing("openai", BillingPolicy::MeteredOnly),
            1
        );

        let sub = pool
            .acquire_with_billing("openai", BillingPolicy::SubscriptionOnly)
            .await
            .unwrap();
        assert_eq!(sub.account_id, "openai-sub-1");
        assert_eq!(sub.billing_class, BillingClass::Subscription);

        let metered = pool
            .acquire_with_billing("openai", BillingPolicy::MeteredOnly)
            .await
            .unwrap();
        assert_eq!(metered.account_id, "openai-key-1");
        assert_eq!(metered.billing_class, BillingClass::Metered);

        pool.report_rate_limit("openai-sub-1", Duration::from_secs(60));
        assert!(matches!(
            pool.acquire_with_billing("openai", BillingPolicy::SubscriptionOnly).await,
            Err(AuthError::NoAccountAvailable(ref p)) if p == "openai"
        ));
        let still_metered = pool
            .acquire_with_billing("openai", BillingPolicy::MeteredOnly)
            .await
            .unwrap();
        assert_eq!(still_metered.account_id, "openai-key-1");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn external_cmd_runs_through_cmd_exe_on_windows() {
        let dir = tempdir().unwrap();
        let vault = CredentialVault::new(dir.path());
        vault
            .upsert_account(AccountRecord {
                id: "ext-1".into(),
                provider: "openai".into(),
                label: "ext".into(),
                method: AuthMethod::ExternalCmd,
                token: None,
                external_cmd: Some("echo win-ext-token".into()),
                model_override: None,
                oauth_client_id: None,
            })
            .unwrap();
        let specs = ProviderAuthSpec::builtin_registry();
        let pool = AccountPool::load(vault, specs, reqwest::Client::new()).unwrap();
        let acquired = pool.acquire("openai").await.unwrap();
        assert_eq!(acquired.account_id, "ext-1");
        assert_eq!(acquired.token, "win-ext-token");
    }
}
