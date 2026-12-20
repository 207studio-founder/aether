use crate::status::unix_ms_now;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;
#[cfg(unix)]
use tokio::sync::{broadcast, Mutex};
use uuid::Uuid;

pub const DEFAULT_RECEIPT_TTL_MS: u64 = 6 * 60 * 60 * 1000;
pub const DEFAULT_DAEMON_IDLE_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedReceipt {
    pub key: String,
    pub state_hash: String,
    pub cmd: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub output_hash: String,
    pub folded_output: String,
    pub created_unix_ms: u64,
}

pub fn receipt_cache_key(state_hash: &str, cwd_rel: &str, cmd: &str, env_hash: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aether-receipt-v1\0");
    hasher.update(state_hash.as_bytes());
    hasher.update(b"\0");
    hasher.update(cwd_rel.as_bytes());
    hasher.update(b"\0");
    hasher.update(cmd.as_bytes());
    hasher.update(b"\0");
    hasher.update(env_hash.as_bytes());
    hasher.finalize().to_hex().to_string()
}

#[derive(Debug, Clone)]
pub struct FileReceiptCache {
    dir: PathBuf,
    ttl_ms: u64,
}

impl FileReceiptCache {
    pub fn new(dir: impl Into<PathBuf>, ttl_ms: u64) -> Self {
        Self {
            dir: dir.into(),
            ttl_ms,
        }
    }

    pub fn lookup(&self, key: &str) -> Option<CachedReceipt> {
        let path = self.entry_path(key)?;
        let raw = fs::read_to_string(&path).ok()?;
        let rec: CachedReceipt = serde_json::from_str(&raw).ok()?;
        if rec.key != key {
            return None;
        }
        if self.ttl_ms > 0 && unix_ms_now().saturating_sub(rec.created_unix_ms) > self.ttl_ms {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(rec)
    }

    pub fn store(&self, receipt: &CachedReceipt) -> Result<(), String> {
        let path = self
            .entry_path(&receipt.key)
            .ok_or_else(|| format!("invalid receipt key `{}`", receipt.key))?;
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(receipt).map_err(|e| e.to_string())?;
        let tmp = self.dir.join(format!(".tmp-rcpt-{}", Uuid::new_v4()));
        {
            let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
            f.write_all(&bytes).map_err(|e| e.to_string())?;
            let _ = f.sync_all();
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    }

    fn entry_path(&self, key: &str) -> Option<PathBuf> {
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(self.dir.join(format!("{key}.json")))
    }
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ServiceReq {
    Ping,
    Lookup { key: String },
    Claim { key: String },
    Release { key: String },
    Store { receipt: CachedReceipt },
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ServiceResp {
    Ok,
    Hit { receipt: CachedReceipt },
    Miss,
    Run,
    Err { message: String },
}

#[cfg(unix)]
struct InFlightClaim {
    tx: broadcast::Sender<Option<CachedReceipt>>,
    expires_at: std::time::Instant,
}

#[cfg(unix)]
struct ServiceState {
    cache: FileReceiptCache,
    in_flight: Mutex<HashMap<String, InFlightClaim>>,
    active_conns: AtomicUsize,
    last_activity: Mutex<std::time::Instant>,
}

#[cfg(unix)]
pub async fn serve_auto_idle_receipt_daemon(
    socket_path: &Path,
    cache_dir: &Path,
    idle_timeout: Duration,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create socket dir: {e}"))?;
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)
        .map_err(|e| format!("bind {}: {e}", socket_path.display()))?;
    let state = Arc::new(ServiceState {
        cache: FileReceiptCache::new(cache_dir, DEFAULT_RECEIPT_TTL_MS),
        in_flight: Mutex::new(HashMap::new()),
        active_conns: AtomicUsize::new(0),
        last_activity: Mutex::new(std::time::Instant::now()),
    });

    let poll = (idle_timeout / 4)
        .max(Duration::from_millis(25))
        .min(Duration::from_secs(1));

    loop {
        let accept_res = tokio::time::timeout(poll, listener.accept()).await;
        match accept_res {
            Ok(Ok((stream, _))) => {
                *state.last_activity.lock().await = std::time::Instant::now();
                state.active_conns.fetch_add(1, Ordering::SeqCst);
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                *st.last_activity.lock().await = std::time::Instant::now();
                                let resp = match serde_json::from_str::<ServiceReq>(line.trim()) {
                                    Ok(ServiceReq::Ping) => ServiceResp::Ok,
                                    Ok(ServiceReq::Lookup { key }) => match st.cache.lookup(&key) {
                                        Some(receipt) => ServiceResp::Hit { receipt },
                                        None => ServiceResp::Miss,
                                    },
                                    Ok(ServiceReq::Claim { key }) => {
                                        if let Some(receipt) = st.cache.lookup(&key) {
                                            ServiceResp::Hit { receipt }
                                        } else {
                                            let existing_rx = {
                                                let now = std::time::Instant::now();
                                                let mut map = st.in_flight.lock().await;
                                                map.retain(|_, v| v.expires_at > now);
                                                if let Some(claim) = map.get(&key) {
                                                    Some(claim.tx.subscribe())
                                                } else {
                                                    let (tx, _) = broadcast::channel(4);
                                                    map.insert(
                                                        key.clone(),
                                                        InFlightClaim {
                                                            tx,
                                                            expires_at: now
                                                                + Duration::from_secs(900),
                                                        },
                                                    );
                                                    None
                                                }
                                            };
                                            if let Some(mut rx) = existing_rx {
                                                match rx.recv().await {
                                                    Ok(Some(receipt)) => {
                                                        ServiceResp::Hit { receipt }
                                                    }
                                                    _ => ServiceResp::Miss,
                                                }
                                            } else {
                                                ServiceResp::Run
                                            }
                                        }
                                    }
                                    Ok(ServiceReq::Release { key }) => {
                                        let mut map = st.in_flight.lock().await;
                                        if let Some(claim) = map.remove(&key) {
                                            let _ = claim.tx.send(None);
                                        }
                                        ServiceResp::Ok
                                    }
                                    Ok(ServiceReq::Store { receipt }) => {
                                        let key = receipt.key.clone();
                                        let store_res = st.cache.store(&receipt);
                                        let mut map = st.in_flight.lock().await;
                                        if let Some(claim) = map.remove(&key) {
                                            let _ = claim.tx.send(Some(receipt));
                                        }
                                        match store_res {
                                            Ok(()) => ServiceResp::Ok,
                                            Err(message) => ServiceResp::Err { message },
                                        }
                                    }
                                    Err(e) => ServiceResp::Err {
                                        message: e.to_string(),
                                    },
                                };
                                let encoded = serde_json::to_string(&resp).unwrap_or_default();
                                if write_half
                                    .write_all(format!("{encoded}\n").as_bytes())
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    st.active_conns.fetch_sub(1, Ordering::SeqCst);
                    *st.last_activity.lock().await = std::time::Instant::now();
                });
            }
            Ok(Err(e)) => return Err(format!("accept failed: {e}")),
            Err(_) => {
                let active = state.active_conns.load(Ordering::SeqCst);
                let inflight_empty = state.in_flight.lock().await.is_empty();
                let idle_elapsed = state.last_activity.lock().await.elapsed();
                if active == 0 && inflight_empty && idle_elapsed >= idle_timeout {
                    let _ = fs::remove_file(socket_path);
                    return Ok(());
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReceiptCacheClient {
    cache: FileReceiptCache,
    #[cfg(unix)]
    socket_path: Option<PathBuf>,
}

impl ReceiptCacheClient {
    pub fn new(cache_dir: impl Into<PathBuf>, socket_path: Option<PathBuf>) -> Self {
        #[cfg(not(unix))]
        let _ = socket_path;
        Self {
            cache: FileReceiptCache::new(cache_dir, DEFAULT_RECEIPT_TTL_MS),
            #[cfg(unix)]
            socket_path,
        }
    }

    pub async fn claim_or_lookup(&self, key: &str) -> Option<CachedReceipt> {
        #[cfg(unix)]
        if let Some(sock) = &self.socket_path {
            if let Some(resp) = send_unix_req(sock, &ServiceReq::Claim { key: key.to_string() }).await {
                if let ServiceResp::Hit { receipt } = resp {
                    return Some(receipt);
                }
                return None;
            }
        }
        self.cache.lookup(key)
    }

    pub async fn release(&self, key: &str) {
        #[cfg(unix)]
        if let Some(sock) = &self.socket_path {
            let _ = send_unix_req(
                sock,
                &ServiceReq::Release {
                    key: key.to_string(),
                },
            )
            .await;
        }
        #[cfg(not(unix))]
        {
            let _ = key;
        }
    }

    pub async fn store(&self, receipt: CachedReceipt) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(sock) = &self.socket_path {
            if let Some(ServiceResp::Ok) =
                send_unix_req(sock, &ServiceReq::Store { receipt: receipt.clone() }).await
            {
                return Ok(());
            }
        }
        self.cache.store(&receipt)
    }
}

#[cfg(unix)]
async fn send_unix_req(socket_path: &Path, req: &ServiceReq) -> Option<ServiceResp> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(socket_path).await.ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let payload = serde_json::to_string(req).ok()?;
    write_half
        .write_all(format!("{payload}\n").as_bytes())
        .await
        .ok()?;
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await.ok()?;
    serde_json::from_str(line.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn file_receipt_cache_stores_and_hits_by_state_and_cmd_key() {
        let dir = tempdir().unwrap();
        let cache = FileReceiptCache::new(dir.path(), DEFAULT_RECEIPT_TTL_MS);
        let key = receipt_cache_key("state_abc", ".", "echo ok", "env0");
        assert!(cache.lookup(&key).is_none());
        let rec = CachedReceipt {
            key: key.clone(),
            state_hash: "state_abc".into(),
            cmd: "echo ok".into(),
            exit_code: 0,
            elapsed_ms: 42,
            output_hash: "out123".into(),
            folded_output: "ok".into(),
            created_unix_ms: unix_ms_now(),
        };
        cache.store(&rec).unwrap();
        assert_eq!(cache.lookup(&key), Some(rec));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_idle_receipt_daemon_deduplicates_single_flight_and_exits_when_idle() {
        let dir = tempdir().unwrap();
        let sock = dir.path().join("receipts.sock");
        let cache_dir = dir.path().join("cache");
        let sock_srv = sock.clone();
        let cache_srv = cache_dir.clone();

        let daemon = tokio::spawn(async move {
            serve_auto_idle_receipt_daemon(&sock_srv, &cache_srv, Duration::from_millis(250)).await
        });

        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(sock.exists());

        let key = receipt_cache_key("s1", ".", "verify", "e1");
        let client_a = ReceiptCacheClient::new(&cache_dir, Some(sock.clone()));
        let client_b = ReceiptCacheClient::new(&cache_dir, Some(sock.clone()));

        assert!(client_a.claim_or_lookup(&key).await.is_none());

        let key_b = key.clone();
        let waiter = tokio::spawn(async move { client_b.claim_or_lookup(&key_b).await });
        tokio::time::sleep(Duration::from_millis(40)).await;

        let rec = CachedReceipt {
            key: key.clone(),
            state_hash: "s1".into(),
            cmd: "verify".into(),
            exit_code: 0,
            elapsed_ms: 99,
            output_hash: "hash99".into(),
            folded_output: "passed".into(),
            created_unix_ms: unix_ms_now(),
        };
        client_a.store(rec.clone()).await.unwrap();

        let got_b = waiter.await.unwrap();
        assert_eq!(got_b, Some(rec));

        let res = tokio::time::timeout(Duration::from_secs(3), daemon)
            .await
            .expect("daemon must auto-exit when idle")
            .unwrap();
        assert!(res.is_ok());
        assert!(!sock.exists(), "socket removed on idle exit");
    }
}
