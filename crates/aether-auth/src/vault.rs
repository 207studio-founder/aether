use crate::config::AuthMethod;
use crate::error::AuthError;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_epoch_s: Option<u64>,
    pub token_type: Option<String>,
    pub scope: Option<String>,
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"[REDACTED]")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at_epoch_s", &self.expires_at_epoch_s)
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: String,
    pub provider: String,
    pub label: String,
    pub method: AuthMethod,
    pub token: Option<TokenSet>,
    pub external_cmd: Option<String>,
    pub model_override: Option<String>,
    #[serde(default)]
    pub oauth_client_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultPayload {
    accounts: BTreeMap<String, AccountRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct EncryptedVaultFile {
    version: u8,
    nonce_b64: String,
    ciphertext_b64: String,
}

pub struct CredentialVault {
    dir: PathBuf,
    vault_path: PathBuf,
    key_path: PathBuf,
    lock_path: PathBuf,
    in_proc_lock: Mutex<()>,
}

impl CredentialVault {
    pub fn new(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let vault_path = dir.join("vault.enc.json");
        let key_path = dir.join("vault.key");
        let lock_path = dir.join("vault.lock");
        Self {
            dir,
            vault_path,
            key_path,
            lock_path,
            in_proc_lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn load_or_create_host_id(&self) -> Result<String, AuthError> {
        let _proc_guard = self
            .in_proc_lock
            .lock()
            .map_err(|_| AuthError::Crypto("vault mutex poisoned".into()))?;
        let _flock = self.acquire_flock()?;
        let host_path = self.dir.join("host_id");
        if host_path.exists() {
            let existing = fs::read_to_string(&host_path)?.trim().to_string();
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let generated = format!("urn:uuid:{}", Uuid::new_v4());
        atomic_write_restricted(&host_path, generated.as_bytes())?;
        Ok(generated)
    }

    pub fn load_accounts(&self) -> Result<Vec<AccountRecord>, AuthError> {
        let _proc_guard = self
            .in_proc_lock
            .lock()
            .map_err(|_| AuthError::Crypto("vault mutex poisoned".into()))?;
        if !self.vault_path.exists() {
            return Ok(Vec::new());
        }
        let _flock = self.acquire_flock()?;
        self.load_accounts_locked()
    }

    pub fn upsert_account(&self, record: AccountRecord) -> Result<(), AuthError> {
        let _proc_guard = self
            .in_proc_lock
            .lock()
            .map_err(|_| AuthError::Crypto("vault mutex poisoned".into()))?;
        let _flock = self.acquire_flock()?;
        let mut map = self
            .load_accounts_locked()?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect::<BTreeMap<_, _>>();
        map.insert(record.id.clone(), record);
        self.save_map_locked(&map)
    }

    pub fn remove_account(&self, id: &str) -> Result<bool, AuthError> {
        let _proc_guard = self
            .in_proc_lock
            .lock()
            .map_err(|_| AuthError::Crypto("vault mutex poisoned".into()))?;
        let _flock = self.acquire_flock()?;
        let mut map = self
            .load_accounts_locked()?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect::<BTreeMap<_, _>>();
        let removed = map.remove(id).is_some();
        if removed {
            self.save_map_locked(&map)?;
        }
        Ok(removed)
    }

    fn load_accounts_locked(&self) -> Result<Vec<AccountRecord>, AuthError> {
        if !self.vault_path.exists() {
            return Ok(Vec::new());
        }
        if !self.key_path.exists() {
            return Err(AuthError::Crypto(
                "vault.enc.json exists without vault.key; refusing to overwrite".into(),
            ));
        }
        let key = self.load_or_create_key_locked()?;
        let raw = fs::read_to_string(&self.vault_path)?;
        let enc: EncryptedVaultFile = serde_json::from_str(&raw)?;
        if enc.version != 1 {
            return Err(AuthError::Crypto(format!(
                "unsupported vault version: {}",
                enc.version
            )));
        }
        let nonce_bytes = STANDARD
            .decode(&enc.nonce_b64)
            .map_err(|e| AuthError::Crypto(e.to_string()))?;
        if nonce_bytes.len() != 12 {
            return Err(AuthError::Crypto(format!(
                "invalid vault nonce length: {} (expected 12)",
                nonce_bytes.len()
            )));
        }
        let ciphertext = STANDARD
            .decode(&enc.ciphertext_b64)
            .map_err(|e| AuthError::Crypto(e.to_string()))?;

        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| AuthError::Crypto(e.to_string()))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = cipher
            .decrypt(nonce, ciphertext.as_ref())
            .map_err(|e| AuthError::Crypto(format!("decrypt failed: {e}")))?;

        let payload: VaultPayload = serde_json::from_slice(&plaintext)?;
        Ok(payload.accounts.into_values().collect())
    }

    fn save_map_locked(&self, accounts: &BTreeMap<String, AccountRecord>) -> Result<(), AuthError> {
        fs::create_dir_all(&self.dir)?;
        let key = self.load_or_create_key_locked()?;
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| AuthError::Crypto(e.to_string()))?;

        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let payload = VaultPayload {
            accounts: accounts.clone(),
        };
        let plaintext = serde_json::to_vec(&payload)?;
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_ref())
            .map_err(|e| AuthError::Crypto(format!("encrypt failed: {e}")))?;

        let enc = EncryptedVaultFile {
            version: 1,
            nonce_b64: STANDARD.encode(nonce_bytes),
            ciphertext_b64: STANDARD.encode(ciphertext),
        };
        let encoded = serde_json::to_vec_pretty(&enc)?;
        atomic_write_restricted(&self.vault_path, &encoded)?;
        Ok(())
    }

    fn load_or_create_key_locked(&self) -> Result<[u8; 32], AuthError> {
        if self.key_path.exists() {
            verify_owner_only_mode(&self.key_path)?;
            let b64 = fs::read_to_string(&self.key_path)?;
            let bytes = STANDARD
                .decode(b64.trim())
                .map_err(|e| AuthError::Crypto(e.to_string()))?;
            if bytes.len() != 32 {
                return Err(AuthError::Crypto("invalid vault key length".into()));
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }
        fs::create_dir_all(&self.dir)?;
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        let encoded = STANDARD.encode(key);
        atomic_write_restricted(&self.key_path, encoded.as_bytes())?;
        Ok(key)
    }

    fn acquire_flock(&self) -> Result<FlockGuard, AuthError> {
        fs::create_dir_all(&self.dir)?;
        let file = open_restricted_append(&self.lock_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(FlockGuard { _file: file })
    }
}

struct FlockGuard {
    _file: fs::File,
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            use std::os::unix::io::AsRawFd;
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn open_restricted_append(path: &Path) -> Result<fs::File, AuthError> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}

fn atomic_write_restricted(path: &Path, bytes: &[u8]) -> Result<(), AuthError> {
    let parent = path
        .parent()
        .ok_or_else(|| AuthError::InvalidConfig("path has no parent".into()))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let write_res = (|| -> Result<(), AuthError> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(unix)]
fn verify_owner_only_mode(path: &Path) -> Result<(), AuthError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)?.permissions().mode() & 0o077;
    if mode != 0 {
        return Err(AuthError::Crypto(format!(
            "insecure permissions on {:?}; expected 0600",
            path
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_owner_only_mode(_path: &Path) -> Result<(), AuthError> {
    Ok(())
}
