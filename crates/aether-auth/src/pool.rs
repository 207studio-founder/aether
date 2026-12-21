use crate::config::{AuthMethod, BillingClass, BillingPolicy, ProviderAuthSpec};
use crate::error::AuthError;
use crate::pkce::refresh_oauth_token;
use crate::vault::{AccountRecord, CredentialVault, TokenSet};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::sync::Mutex;

const MAX_COOLDOWN_SECS: u64 = 86_400;
const EXTERNAL_CMD_TIMEOUT_SECS: u64 = 30;
const MAX_EXTERNAL_CMD_BYTES: usize = 64 * 1024;

#[cfg(unix)]
fn external_shell_command(cmd: &str) -> Result<Command, AuthError> {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(cmd);
    Ok(command)
}

#[cfg(windows)]
fn external_shell_command(cmd: &str) -> Result<Command, AuthError> {
    use std::os::windows::process::CommandExt;
    let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut command = Command::new(shell);
    command.as_std_mut().raw_arg(format!("/D /S /C \"{cmd}\""));
    Ok(command)
}

#[cfg(not(any(unix, windows)))]
fn external_shell_command(_cmd: &str) -> Result<Command, AuthError> {
    Err(AuthError::ExternalCmd(
        "external_cmd is not supported on this platform".into(),
    ))
}

#[derive(Clone)]
pub struct AcquiredAuth {
    pub account_id: String,
    pub provider: String,
    pub method: AuthMethod,
    pub billing_class: BillingClass,
    pub header_name: String,
    pub header_value: String,
    pub token: String,
}

impl fmt::Debug for AcquiredAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcquiredAuth")
            .field("account_id", &self.account_id)
            .field("provider", &self.provider)
            .field("method", &self.method)
            .field("billing_class", &self.billing_class)
            .field("header_name", &self.header_name)
            .field("header_value", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct AccountStatus {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub method: AuthMethod,
    pub billing_class: BillingClass,
    pub cooldown_remaining_s: u64,
    pub expires_in_s: Option<i64>,
}

struct AccountEntry {
    record: AccountRecord,
    refresh_lock: Arc<Mutex<()>>,
    cooldown_until: Option<Instant>,
    cmd_cache_expires: Option<Instant>,
    generation: u64,
}

pub struct AccountPool {
    vault: CredentialVault,
    specs: HashMap<String, ProviderAuthSpec>,
    http: reqwest::Client,
    entries: RwLock<Vec<AccountEntry>>,
    rr_cursor: RwLock<HashMap<String, usize>>,
    cooldown_store: Option<PathBuf>,
}

impl AccountPool {
    pub fn load(
        vault: CredentialVault,
        specs: HashMap<String, ProviderAuthSpec>,
        http: reqwest::Client,
    ) -> Result<Self, AuthError> {
        let records = vault.load_accounts()?;
        let entries = records
            .into_iter()
            .map(|record| AccountEntry {
                record,
                refresh_lock: Arc::new(Mutex::new(())),
                cooldown_until: None,
                cmd_cache_expires: None,
                generation: 1,
            })
            .collect();
        Ok(Self {
            vault,
            specs,
            http,
            entries: RwLock::new(entries),
            rr_cursor: RwLock::new(HashMap::new()),
            cooldown_store: None,
        })
    }

    pub fn with_cooldown_store(mut self, path: PathBuf) -> Self {
        self.cooldown_store = Some(path);
        self.sync_cooldowns_from_disk();
        self
    }

    fn sync_cooldowns_from_disk(&self) {
        let Some(path) = &self.cooldown_store else {
            return;
        };
        let disk = read_cooldown_map(path);
        if disk.is_empty() {
            return;
        }
        let now_epoch = now_epoch_s();
        let now_inst = Instant::now();
        let mut guard = self.entries.write().unwrap();
        for entry in guard.iter_mut() {
            if let Some(&until_epoch) = disk.get(&entry.record.id) {
                if until_epoch > now_epoch {
                    let rem = (until_epoch - now_epoch).min(MAX_COOLDOWN_SECS);
                    if let Some(deadline) = now_inst.checked_add(Duration::from_secs(rem)) {
                        let should_update = entry
                            .cooldown_until
                            .map(|cur| deadline > cur)
                            .unwrap_or(true);
                        if should_update {
                            entry.cooldown_until = Some(deadline);
                        }
                    }
                }
            }
        }
    }

    pub fn spec(&self, provider: &str) -> Option<&ProviderAuthSpec> {
        self.specs.get(provider)
    }

    pub fn specs(&self) -> &HashMap<String, ProviderAuthSpec> {
        &self.specs
    }

    pub fn add_or_update(&self, record: AccountRecord) -> Result<(), AuthError> {
        self.vault.upsert_account(record.clone())?;
        let mut guard = self.entries.write().unwrap();
        if let Some(existing) = guard.iter_mut().find(|e| e.record.id == record.id) {
            existing.record = record;
            existing.cooldown_until = None;
            existing.cmd_cache_expires = None;
            existing.generation = existing.generation.saturating_add(1);
        } else {
            guard.push(AccountEntry {
                record,
                refresh_lock: Arc::new(Mutex::new(())),
                cooldown_until: None,
                cmd_cache_expires: None,
                generation: 1,
            });
        }
        Ok(())
    }

    pub fn remove(&self, account_id: &str) -> Result<bool, AuthError> {
        let removed = self.vault.remove_account(account_id)?;
        if removed {
            let mut guard = self.entries.write().unwrap();
            guard.retain(|e| e.record.id != account_id);
        }
        Ok(removed)
    }

    pub fn list_status(&self) -> Vec<AccountStatus> {
        let now_inst = Instant::now();
        let now_epoch = now_epoch_s();
        let guard = self.entries.read().unwrap();
        guard
            .iter()
            .map(|e| {
                let cooldown_remaining_s = e
                    .cooldown_until
                    .and_then(|u| u.checked_duration_since(now_inst))
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let expires_in_s = e
                    .record
                    .token
                    .as_ref()
                    .and_then(|t| t.expires_at_epoch_s)
                    .map(|exp| exp as i64 - now_epoch as i64);
                AccountStatus {
                    id: e.record.id.clone(),
                    provider: e.record.provider.clone(),
                    label: e.record.label.clone(),
                    method: e.record.method,
                    billing_class: e.record.method.billing_class(),
                    cooldown_remaining_s,
                    expires_in_s,
                }
            })
            .collect()
    }

    pub fn provider_account_count(&self, provider: &str) -> usize {
        self.entries
            .read()
            .unwrap()
            .iter()
            .filter(|e| e.record.provider == provider)
            .count()
    }

    pub fn provider_account_count_for_billing(
        &self,
        provider: &str,
        policy: BillingPolicy,
    ) -> usize {
        let guard = self.entries.read().unwrap();
        let all: Vec<&AccountEntry> = guard
            .iter()
            .filter(|e| e.record.provider == provider)
            .collect();
        let Some(target_class) = resolve_billing_class(&all, policy) else {
            return 0;
        };
        all.iter()
            .filter(|e| e.record.method.billing_class() == target_class)
            .count()
    }

    pub fn healthy_account_count_for_billing(
        &self,
        provider: &str,
        policy: BillingPolicy,
    ) -> usize {
        self.sync_cooldowns_from_disk();
        let now = Instant::now();
        let guard = self.entries.read().unwrap();
        let all: Vec<&AccountEntry> = guard
            .iter()
            .filter(|e| e.record.provider == provider)
            .collect();
        let Some(target_class) = resolve_billing_class(&all, policy) else {
            return 0;
        };
        all.iter()
            .filter(|e| {
                e.record.method.billing_class() == target_class
                    && e.cooldown_until.map(|u| u <= now).unwrap_or(true)
            })
            .count()
    }

    pub fn min_cooldown_remaining_for_billing(
        &self,
        provider: &str,
        policy: BillingPolicy,
    ) -> Option<Duration> {
        self.sync_cooldowns_from_disk();
        let now = Instant::now();
        let guard = self.entries.read().unwrap();
        let all: Vec<&AccountEntry> = guard
            .iter()
            .filter(|e| e.record.provider == provider)
            .collect();
        let target_class = resolve_billing_class(&all, policy)?;
        let mut min_rem: Option<Duration> = None;
        for entry in all
            .into_iter()
            .filter(|e| e.record.method.billing_class() == target_class)
        {
            let rem = entry
                .cooldown_until
                .and_then(|u| u.checked_duration_since(now))
                .unwrap_or(Duration::ZERO);
            min_rem = Some(match min_rem {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        }
        min_rem
    }

    pub fn report_rate_limit(&self, account_id: &str, retry_after: Duration) {
        let clamped = retry_after.min(Duration::from_secs(MAX_COOLDOWN_SECS));
        let deadline = Instant::now().checked_add(clamped);
        let mut guard = self.entries.write().unwrap();
        if let Some(entry) = guard.iter_mut().find(|e| e.record.id == account_id) {
            entry.cooldown_until = deadline;
        }
        drop(guard);
        if let Some(path) = &self.cooldown_store {
            let until_epoch = now_epoch_s().saturating_add(clamped.as_secs().max(1));
            persist_cooldown_entry(path, account_id, until_epoch);
        }
    }

    pub async fn acquire(&self, provider: &str) -> Result<AcquiredAuth, AuthError> {
        self.acquire_with_billing(provider, BillingPolicy::StrictIsolated)
            .await
    }

    pub async fn acquire_with_billing(
        &self,
        provider: &str,
        policy: BillingPolicy,
    ) -> Result<AcquiredAuth, AuthError> {
        let spec = self
            .specs
            .get(provider)
            .ok_or_else(|| AuthError::ProviderNotFound(provider.to_string()))?
            .clone();

        let (account_id, lock) = self.pick_candidate_for_billing(provider, policy)?;
        let _flight_guard = lock.lock().await;

        let (mut record, cmd_cache_expires, gen_before) = {
            let now = Instant::now();
            let guard = self.entries.read().unwrap();
            let entry = guard
                .iter()
                .find(|e| e.record.id == account_id)
                .ok_or_else(|| AuthError::NoAccountAvailable(provider.to_string()))?;
            if entry.cooldown_until.map(|u| u > now).unwrap_or(false) {
                return Err(AuthError::NoAccountAvailable(provider.to_string()));
            }
            (entry.record.clone(), entry.cmd_cache_expires, entry.generation)
        };

        let token_str = match record.method {
            AuthMethod::ApiKey => record
                .token
                .as_ref()
                .map(|t| t.access_token.clone())
                .ok_or_else(|| AuthError::NoAccountAvailable(provider.to_string()))?,
            AuthMethod::OAuthPkce | AuthMethod::OAuthDevice => {
                let needs_refresh = match &record.token {
                    None => true,
                    Some(t) => is_expiring_soon(t.expires_at_epoch_s, 60),
                };
                if needs_refresh {
                    let refresh_tok = record
                        .token
                        .as_ref()
                        .and_then(|t| t.refresh_token.clone())
                        .ok_or_else(|| {
                            AuthError::OAuth("token expired and no refresh_token present".into())
                        })?;
                    let refreshed = refresh_oauth_token(
                        &self.http,
                        &spec,
                        &refresh_tok,
                        record.oauth_client_id.as_deref(),
                    )
                    .await?;
                    let tok_val = refreshed.access_token.clone();

                    let should_persist = {
                        let mut guard = self.entries.write().unwrap();
                        if let Some(e) = guard.iter_mut().find(|e| e.record.id == account_id) {
                            if e.generation == gen_before {
                                record.token = Some(refreshed);
                                e.record = record.clone();
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if should_persist {
                        let _ = self.vault.upsert_account(record.clone());
                    } else {
                        return Err(AuthError::NoAccountAvailable(provider.to_string()));
                    }
                    tok_val
                } else {
                    record.token.as_ref().unwrap().access_token.clone()
                }
            }
            AuthMethod::ExternalCmd => {
                let cache_valid = cmd_cache_expires
                    .map(|exp| exp > Instant::now())
                    .unwrap_or(false);
                if cache_valid {
                    if let Some(t) = &record.token {
                        t.access_token.clone()
                    } else {
                        self.exec_external_cmd(&mut record).await?
                    }
                } else {
                    self.exec_external_cmd(&mut record).await?
                }
            }
        };

        Ok(build_acquired_auth(spec, record, token_str))
    }

    pub async fn force_refresh(
        &self,
        provider: &str,
        account_id: &str,
    ) -> Result<AcquiredAuth, AuthError> {
        let spec = self
            .specs
            .get(provider)
            .ok_or_else(|| AuthError::ProviderNotFound(provider.to_string()))?
            .clone();

        let (lock, gen_before) = {
            let guard = self.entries.read().unwrap();
            let entry = guard
                .iter()
                .find(|e| e.record.id == account_id && e.record.provider == provider)
                .ok_or_else(|| AuthError::NoAccountAvailable(provider.to_string()))?;
            (entry.refresh_lock.clone(), entry.generation)
        };
        let _flight_guard = lock.lock().await;

        let mut record = {
            let guard = self.entries.read().unwrap();
            let entry = guard
                .iter()
                .find(|e| e.record.id == account_id && e.record.provider == provider)
                .ok_or_else(|| AuthError::NoAccountAvailable(provider.to_string()))?;
            if !matches!(
                entry.record.method,
                AuthMethod::OAuthPkce | AuthMethod::OAuthDevice
            ) {
                return Err(AuthError::NoAccountAvailable(provider.to_string()));
            }
            entry.record.clone()
        };

        let refresh_tok = record
            .token
            .as_ref()
            .and_then(|t| t.refresh_token.clone())
            .ok_or_else(|| AuthError::OAuth("missing refresh_token for force refresh".into()))?;
        let refreshed = refresh_oauth_token(
            &self.http,
            &spec,
            &refresh_tok,
            record.oauth_client_id.as_deref(),
        )
        .await?;
        let token_str = refreshed.access_token.clone();

        let should_persist = {
            let mut guard = self.entries.write().unwrap();
            if let Some(e) = guard.iter_mut().find(|e| e.record.id == account_id) {
                if e.generation == gen_before {
                    record.token = Some(refreshed);
                    e.record = record.clone();
                    e.cooldown_until = None;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !should_persist {
            return Err(AuthError::NoAccountAvailable(provider.to_string()));
        }
        let _ = self.vault.upsert_account(record.clone());

        Ok(build_acquired_auth(spec, record, token_str))
    }

    async fn exec_external_cmd(&self, record: &mut AccountRecord) -> Result<String, AuthError> {
        let cmd_str = record
            .external_cmd
            .as_deref()
            .ok_or_else(|| AuthError::ExternalCmd("missing external_cmd".into()))?;
        let child = external_shell_command(cmd_str)?
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let output = tokio::time::timeout(
            Duration::from_secs(EXTERNAL_CMD_TIMEOUT_SECS),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| AuthError::ExternalCmd("command timed out".into()))??;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(AuthError::ExternalCmd(err.trim().to_string()));
        }
        let slice = if output.stdout.len() > MAX_EXTERNAL_CMD_BYTES {
            return Err(AuthError::ExternalCmd("command output exceeded 64KB".into()));
        } else {
            &output.stdout
        };
        let token = String::from_utf8_lossy(slice).trim().to_string();
        if token.is_empty() {
            return Err(AuthError::ExternalCmd("command returned empty token".into()));
        }
        record.token = Some(TokenSet {
            access_token: token.clone(),
            refresh_token: None,
            expires_at_epoch_s: None,
            token_type: Some("Bearer".into()),
            scope: None,
        });
        let mut guard = self.entries.write().unwrap();
        if let Some(e) = guard.iter_mut().find(|e| e.record.id == record.id) {
            e.record = record.clone();
            e.cmd_cache_expires = Instant::now().checked_add(Duration::from_secs(300));
        }
        Ok(token)
    }

    fn pick_candidate_for_billing(
        &self,
        provider: &str,
        policy: BillingPolicy,
    ) -> Result<(String, Arc<Mutex<()>>), AuthError> {
        self.sync_cooldowns_from_disk();
        let now = Instant::now();
        let guard = self.entries.read().unwrap();
        let provider_entries: Vec<&AccountEntry> = guard
            .iter()
            .filter(|e| e.record.provider == provider)
            .collect();
        if provider_entries.is_empty() {
            return Err(AuthError::NoAccountAvailable(provider.to_string()));
        }
        let target_class = resolve_billing_class(&provider_entries, policy)
            .ok_or_else(|| AuthError::MixedBillingPool(provider.to_string()))?;
        let healthy: Vec<&AccountEntry> = provider_entries
            .into_iter()
            .filter(|e| {
                e.record.method.billing_class() == target_class
                    && e.cooldown_until.map(|u| u <= now).unwrap_or(true)
            })
            .collect();
        if healthy.is_empty() {
            return Err(AuthError::NoAccountAvailable(provider.to_string()));
        }

        let cursor_key = format!(
            "{provider}:{}",
            match target_class {
                BillingClass::Subscription => "subscription",
                BillingClass::Metered => "metered",
            }
        );
        let mut cursors = self.rr_cursor.write().unwrap();
        let seed = if self.cooldown_store.is_some() {
            std::process::id() as usize
        } else {
            0
        };
        let idx = cursors.entry(cursor_key).or_insert(seed);
        let chosen = healthy[*idx % healthy.len()];
        *idx = idx.wrapping_add(1);
        Ok((chosen.record.id.clone(), chosen.refresh_lock.clone()))
    }
}

fn resolve_billing_class(
    entries: &[&AccountEntry],
    policy: BillingPolicy,
) -> Option<BillingClass> {
    match policy {
        BillingPolicy::StrictIsolated => {
            let has_sub = entries
                .iter()
                .any(|e| e.record.method.billing_class() == BillingClass::Subscription);
            let has_metered = entries
                .iter()
                .any(|e| e.record.method.billing_class() == BillingClass::Metered);
            if has_sub && has_metered {
                return None;
            }
            if has_sub {
                Some(BillingClass::Subscription)
            } else {
                Some(BillingClass::Metered)
            }
        }
        BillingPolicy::SubscriptionOnly => Some(BillingClass::Subscription),
        BillingPolicy::MeteredOnly => Some(BillingClass::Metered),
    }
}

fn read_cooldown_map(path: &Path) -> HashMap<String, u64> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn persist_cooldown_entry(path: &Path, account_id: &str, until_epoch_s: u64) {
    let now = now_epoch_s();
    let mut map = read_cooldown_map(path);
    map.retain(|_, &mut v| v > now);
    map.insert(account_id.to_string(), until_epoch_s);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&map) {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let tmp = parent.join(format!(".tmp-cd-{}", std::process::id()));
        if let Ok(mut f) = fs::File::create(&tmp) {
            if f.write_all(&bytes).is_ok() {
                let _ = f.sync_all();
                let _ = fs::rename(&tmp, path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn build_acquired_auth(
    spec: ProviderAuthSpec,
    record: AccountRecord,
    token_str: String,
) -> AcquiredAuth {
    let is_google_api_key =
        spec.wire == crate::config::WireKind::GoogleGenAi && record.method == AuthMethod::ApiKey;
    let (header_name, header_value) = if is_google_api_key {
        ("x-goog-api-key".to_string(), token_str.clone())
    } else {
        (
            spec.header_name,
            format!("{}{}", spec.header_prefix, token_str),
        )
    };
    let billing_class = record.method.billing_class();
    AcquiredAuth {
        account_id: record.id,
        provider: record.provider,
        method: record.method,
        billing_class,
        header_name,
        header_value,
        token: token_str,
    }
}

fn is_expiring_soon(expires_at_epoch_s: Option<u64>, leeway_s: u64) -> bool {
    let Some(exp) = expires_at_epoch_s else {
        return false;
    };
    now_epoch_s().saturating_add(leeway_s) >= exp
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
