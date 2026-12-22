use clap::Args;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use uuid::Uuid;

pub const DEFAULT_UPDATE_REPO: &str = "207studio-founder/aether";
pub const DEFAULT_UPDATE_TAG: &str = "nightly";
const UPDATE_BASE_URL_ENV: &str = "AETHER_UPDATE_BASE_URL";
const MANIFEST_FILENAME: &str = "manifest.json";

#[derive(Args, Clone, Debug)]
pub struct UpdateArgs {
    #[arg(
        long,
        default_value_t = false,
        help = "Check whether a newer build is available without replacing the binary"
    )]
    pub check: bool,
    #[arg(
        long,
        default_value_t = false,
        help = "Reinstall even when the remote git hash matches this binary"
    )]
    pub force: bool,
    #[arg(
        long,
        default_value = DEFAULT_UPDATE_TAG,
        help = "GitHub release tag to pull (default: nightly)"
    )]
    pub tag: String,
    #[arg(
        long,
        default_value_t = false,
        conflicts_with = "nightly",
        help = "Pull the latest stable (non-prerelease) GitHub release tag"
    )]
    pub stable: bool,
    #[arg(
        long,
        default_value_t = false,
        conflicts_with = "stable",
        help = "Pull the rolling nightly CI prerelease"
    )]
    pub nightly: bool,
    #[arg(
        long,
        default_value = DEFAULT_UPDATE_REPO,
        help = "GitHub repository in owner/name form"
    )]
    pub repo: String,
    #[arg(long, default_value_t = false, help = "Print JSON status on stdout")]
    pub json: bool,
}

#[derive(Debug, Deserialize)]
struct ReleaseManifest {
    tag: String,
    version: String,
    git_hash: String,
    #[serde(default)]
    commit: String,
    #[serde(default)]
    published_at: String,
    assets: HashMap<String, ManifestAsset>,
}

#[derive(Debug, Deserialize)]
struct ManifestAsset {
    name: String,
    sha256: String,
}

struct StagedFileGuard {
    path: Option<PathBuf>,
}

impl StagedFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn validate_repo(repo: &str) -> Result<(), String> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return Err(format!("invalid --repo `{repo}` (expected owner/name)"));
    }
    let valid_seg = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !s.contains("..")
    };
    if !valid_seg(owner) || !valid_seg(name) {
        return Err(format!("invalid characters in --repo `{repo}`"));
    }
    Ok(())
}

fn validate_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty()
        || tag.contains("..")
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("invalid --tag `{tag}`"));
    }
    Ok(())
}

fn validate_asset_name(name: &str) -> Result<(), String> {
    if !name.starts_with("aether-")
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!("unsafe asset name in manifest: `{name}`"));
    }
    Ok(())
}

fn validate_sha256_hex(digest: &str) -> Result<String, String> {
    let lower = digest.trim().to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid sha256 digest in manifest: `{digest}`"));
    }
    Ok(lower)
}

fn asset_base_url(repo: &str, tag: &str, base_override: Option<&str>) -> Result<String, String> {
    if let Some(raw) = base_override.map(str::trim).filter(|s| !s.is_empty()) {
        if !(raw.starts_with("https://") || raw.starts_with("http://127.0.0.1")) {
            return Err(format!(
                "refusing insecure {UPDATE_BASE_URL_ENV}: `{raw}` (use https:// or http://127.0.0.1)"
            ));
        }
        return Ok(raw.trim_end_matches('/').to_string());
    }
    validate_repo(repo)?;
    validate_tag(tag)?;
    Ok(format!(
        "https://github.com/{repo}/releases/download/{tag}"
    ))
}

fn select_manifest_asset<'a>(
    manifest: &'a ReleaseManifest,
    target: &str,
) -> Result<(&'a str, &'a ManifestAsset), String> {
    if let Some((k, v)) = manifest.assets.get_key_value(target) {
        return Ok((k.as_str(), v));
    }
    if target == "x86_64-pc-windows-gnu" {
        if let Some((k, v)) = manifest.assets.get_key_value("x86_64-pc-windows-msvc") {
            return Ok((k.as_str(), v));
        }
    }
    let mut available: Vec<&str> = manifest.assets.keys().map(String::as_str).collect();
    available.sort_unstable();
    Err(format!(
        "no release binary for target `{target}` in tag `{}` (available: {}; install from source with `cargo install --git https://github.com/207studio-founder/aether aether-cli`)",
        manifest.tag,
        available.join(", ")
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn staged_temp_path(target_exe: &Path) -> Result<PathBuf, String> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory of {}", target_exe.display()))?;
    let nonce = Uuid::new_v4().simple().to_string();
    let suffix = if cfg!(windows) { ".exe" } else { ".tmp" };
    Ok(parent.join(format!(
        ".aether-update-{}-{}{suffix}",
        std::process::id(),
        &nonce[..8]
    )))
}

fn backup_old_path(target_exe: &Path) -> PathBuf {
    let file_name = target_exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "aether".to_string());
    target_exe.with_file_name(format!("{file_name}.old"))
}

fn verify_staged_executable(staged: &Path) -> Result<String, String> {
    let out = Command::new(staged)
        .arg("--version")
        .output()
        .map_err(|e| format!("failed to execute staged binary {}: {e}", staged.display()))?;
    if !out.status.success() {
        return Err(format!(
            "staged binary --version exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !text.starts_with("aether ") {
        return Err(format!("unexpected --version output from staged binary: `{text}`"));
    }
    Ok(text)
}

fn replace_executable_atomically(
    target_exe: &Path,
    bytes: &[u8],
    smoke_verify: bool,
) -> Result<Option<String>, String> {
    let backup = backup_old_path(target_exe);
    let _ = fs::remove_file(&backup);

    let staged_path = staged_temp_path(target_exe)?;
    let mut guard = StagedFileGuard::new(staged_path);
    {
        let mut file = File::create(guard.path())
            .map_err(|e| format!("create staged file {}: {e}", guard.path().display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write staged binary: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync staged binary: {e}"))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(guard.path(), perms)
            .map_err(|e| format!("chmod staged binary: {e}"))?;
    }

    let verified_version = if smoke_verify {
        Some(verify_staged_executable(guard.path())?)
    } else {
        None
    };

    #[cfg(unix)]
    {
        fs::rename(guard.path(), target_exe).map_err(|e| {
            format!(
                "atomic rename {} -> {} failed: {e}",
                guard.path().display(),
                target_exe.display()
            )
        })?;
        guard.disarm();
    }

    #[cfg(windows)]
    {
        let moved_existing = if target_exe.exists() {
            fs::rename(target_exe, &backup).map_err(|e| {
                format!(
                    "rename running binary {} -> {} failed: {e}",
                    target_exe.display(),
                    backup.display()
                )
            })?;
            true
        } else {
            false
        };
        if let Err(e) = fs::rename(guard.path(), target_exe) {
            if moved_existing {
                let _ = fs::rename(&backup, target_exe);
            }
            return Err(format!(
                "install staged binary {} -> {} failed: {e}",
                guard.path().display(),
                target_exe.display()
            ));
        }
        guard.disarm();
        let _ = fs::remove_file(&backup);
    }

    Ok(verified_version)
}

async fn resolve_effective_tag(
    client: &reqwest::Client,
    args: &UpdateArgs,
    base_override: Option<&str>,
) -> Result<String, String> {
    if args.nightly {
        return Ok(DEFAULT_UPDATE_TAG.to_string());
    }
    if args.stable && base_override.is_none() {
        validate_repo(&args.repo)?;
        let api_url = format!("https://api.github.com/repos/{}/releases/latest", args.repo);
        let resp = client
            .get(&api_url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| format!("query latest stable release {api_url}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "latest stable release lookup failed ({}) for {api_url} (use --nightly for rolling main builds)",
                resp.status()
            ));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("parse latest release response: {e}"))?;
        let tag = body
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "latest release response missing tag_name".to_string())?;
        validate_tag(tag)?;
        return Ok(tag.to_string());
    }
    Ok(args.tag.clone())
}

async fn run_update_impl(
    args: &UpdateArgs,
    current_version: &str,
    current_hash: &str,
    target: &str,
    target_exe: &Path,
    base_override: Option<&str>,
    smoke_verify: bool,
) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .user_agent(format!("aether/{current_version} ({current_hash}; {target})"))
        .build()
        .map_err(|e| format!("build update HTTP client: {e}"))?;
    let effective_tag = resolve_effective_tag(&client, args, base_override).await?;
    let base = asset_base_url(&args.repo, &effective_tag, base_override)?;

    let manifest_url = format!("{base}/{MANIFEST_FILENAME}");
    let resp = client
        .get(&manifest_url)
        .send()
        .await
        .map_err(|e| format!("fetch manifest {manifest_url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "manifest request failed ({}) for {manifest_url}",
            resp.status()
        ));
    }
    let manifest: ReleaseManifest = resp
        .json()
        .await
        .map_err(|e| format!("parse release manifest: {e}"))?;

    let (resolved_target, asset) = select_manifest_asset(&manifest, target)?;
    validate_asset_name(&asset.name)?;
    let expected_sha = validate_sha256_hex(&asset.sha256)?;

    let up_to_date =
        !current_hash.is_empty() && current_hash != "unknown" && manifest.git_hash == current_hash;
    if up_to_date && !args.force {
        return Ok(json!({
            "status": "up_to_date",
            "tag": manifest.tag,
            "current_version": current_version,
            "current_hash": current_hash,
            "remote_version": manifest.version,
            "remote_hash": manifest.git_hash,
            "target": resolved_target,
            "path": target_exe.display().to_string(),
        }));
    }

    if args.check {
        return Ok(json!({
            "status": "update_available",
            "tag": manifest.tag,
            "current_version": current_version,
            "current_hash": current_hash,
            "remote_version": manifest.version,
            "remote_hash": manifest.git_hash,
            "commit": manifest.commit,
            "published_at": manifest.published_at,
            "target": resolved_target,
            "asset": asset.name,
            "sha256": expected_sha,
            "path": target_exe.display().to_string(),
        }));
    }

    let asset_url = format!("{base}/{}", asset.name);
    let bin_resp = client
        .get(&asset_url)
        .send()
        .await
        .map_err(|e| format!("download {asset_url}: {e}"))?;
    if !bin_resp.status().is_success() {
        return Err(format!(
            "binary download failed ({}) for {asset_url}",
            bin_resp.status()
        ));
    }
    let bytes = bin_resp
        .bytes()
        .await
        .map_err(|e| format!("read binary response {asset_url}: {e}"))?;
    if bytes.is_empty() {
        return Err(format!("downloaded binary {asset_url} is empty"));
    }

    let actual_sha = sha256_hex(&bytes);
    if actual_sha != expected_sha {
        return Err(format!(
            "SHA-256 mismatch for {}: expected {expected_sha}, got {actual_sha}",
            asset.name
        ));
    }

    let verified_version = replace_executable_atomically(target_exe, &bytes, smoke_verify)?;

    Ok(json!({
        "status": "updated",
        "tag": manifest.tag,
        "previous_version": current_version,
        "previous_hash": current_hash,
        "version": manifest.version,
        "git_hash": manifest.git_hash,
        "commit": manifest.commit,
        "published_at": manifest.published_at,
        "target": resolved_target,
        "asset": asset.name,
        "sha256": actual_sha,
        "bytes": bytes.len(),
        "verified_version": verified_version,
        "path": target_exe.display().to_string(),
    }))
}

pub async fn run_update(args: UpdateArgs) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("locate current aether binary: {e}"))?;
    let base_override = std::env::var(UPDATE_BASE_URL_ENV).ok();
    let result = run_update_impl(
        &args,
        env!("CARGO_PKG_VERSION"),
        env!("AETHER_GIT_HASH"),
        env!("AETHER_TARGET"),
        &current_exe,
        base_override.as_deref(),
        true,
    )
    .await?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    match result["status"].as_str().unwrap_or("") {
        "up_to_date" => {
            println!(
                "aether {} ({}) is already up to date (tag={}, target={})",
                result["current_version"].as_str().unwrap_or(""),
                result["current_hash"].as_str().unwrap_or(""),
                result["tag"].as_str().unwrap_or(""),
                result["target"].as_str().unwrap_or("")
            );
        }
        "update_available" => {
            println!(
                "update available: {} ({}) -> {} ({}) [tag={}, target={}]",
                result["current_version"].as_str().unwrap_or(""),
                result["current_hash"].as_str().unwrap_or(""),
                result["remote_version"].as_str().unwrap_or(""),
                result["remote_hash"].as_str().unwrap_or(""),
                result["tag"].as_str().unwrap_or(""),
                result["target"].as_str().unwrap_or("")
            );
            println!("run `aether update` to install atomically");
        }
        "updated" => {
            println!(
                "updated aether: {} -> {} ({}) [sha256={}..]",
                result["previous_hash"].as_str().unwrap_or(""),
                result["git_hash"].as_str().unwrap_or(""),
                result["path"].as_str().unwrap_or(""),
                &result["sha256"].as_str().unwrap_or("")[..12]
            );
        }
        other => {
            println!("update status: {other}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_release_server(
        manifest_body: String,
        asset_name: String,
        asset_bytes: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_hits = Arc::new(AtomicUsize::new(0));
        let asset_hits_bg = Arc::clone(&asset_hits);
        let handle = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/manifest.json" {
                    let body = manifest_body.as_bytes();
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else if path == format!("/{asset_name}") {
                    asset_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        asset_bytes.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&asset_bytes).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), asset_hits, handle)
    }

    fn base_args() -> UpdateArgs {
        UpdateArgs {
            check: false,
            force: false,
            tag: "nightly".into(),
            stable: false,
            nightly: false,
            repo: DEFAULT_UPDATE_REPO.into(),
            json: false,
        }
    }

    #[test]
    fn validators_reject_traversal_and_insecure_urls() {
        assert!(validate_repo("207studio-founder/aether").is_ok());
        assert!(validate_repo("bad").is_err());
        assert!(validate_repo("../evil/repo").is_err());
        assert!(validate_tag("nightly").is_ok());
        assert!(validate_tag("v0.2.0").is_ok());
        assert!(validate_tag("../etc").is_err());
        assert!(validate_asset_name("aether-x86_64-pc-windows-msvc.exe").is_ok());
        assert!(validate_asset_name("../aether-evil").is_err());
        assert!(validate_asset_name("other-bin").is_err());
        assert!(asset_base_url("o/r", "nightly", Some("http://evil.example")).is_err());
        assert!(asset_base_url("o/r", "nightly", Some("https://mirror.example/rel/")).is_ok());
        assert!(asset_base_url("o/r", "nightly", Some("http://127.0.0.1:8080")).is_ok());
    }

    #[tokio::test]
    async fn update_skips_download_when_already_current_and_supports_check() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let payload = b"new-binary-payload".to_vec();
        let digest = sha256_hex(&payload);
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "abc1234",
            "commit": "abc1234000000000000000000000000000000000",
            "published_at": "2026-12-22T00:00:00Z",
            "assets": {
                "aarch64-apple-darwin": {
                    "name": "aether-aarch64-apple-darwin",
                    "sha256": digest
                }
            }
        })
        .to_string();

        let (base, hits, server) =
            spawn_mock_release_server(manifest, "aether-aarch64-apple-darwin".into(), payload)
                .await;

        let same = run_update_impl(
            &base_args(),
            "0.1.0",
            "abc1234",
            "aarch64-apple-darwin",
            &target_exe,
            Some(&base),
            false,
        )
        .await
        .unwrap();
        assert_eq!(same["status"], "up_to_date");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let mut check_args = base_args();
        check_args.check = true;
        let avail = run_update_impl(
            &check_args,
            "0.1.0",
            "old0000",
            "aarch64-apple-darwin",
            &target_exe,
            Some(&base),
            false,
        )
        .await
        .unwrap();
        assert_eq!(avail["status"], "update_available");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&target_exe).unwrap(), b"old-binary");

        server.abort();
    }

    #[tokio::test]
    async fn update_verifies_sha256_and_replaces_atomically() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let payload = b"fresh-verified-binary".to_vec();
        let digest = sha256_hex(&payload);
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "def5678",
            "assets": {
                "x86_64-pc-windows-msvc": {
                    "name": "aether-x86_64-pc-windows-msvc.exe",
                    "sha256": digest
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-pc-windows-msvc.exe".into(),
            payload.clone(),
        )
        .await;

        let res = run_update_impl(
            &base_args(),
            "0.1.0",
            "old1111",
            "x86_64-pc-windows-gnu",
            &target_exe,
            Some(&base),
            false,
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "updated");
        assert_eq!(res["target"], "x86_64-pc-windows-msvc");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&target_exe).unwrap(), payload);

        server.abort();
    }

    #[tokio::test]
    async fn update_fails_closed_on_sha256_mismatch_without_touching_binary() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"trusted-original").unwrap();
        let bad_payload = b"tampered-binary".to_vec();
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "bad9999",
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": "0".repeat(64)
                }
            }
        })
        .to_string();

        let (base, _hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            bad_payload,
        )
        .await;

        let err = run_update_impl(
            &base_args(),
            "0.1.0",
            "old1111",
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        assert_eq!(fs::read(&target_exe).unwrap(), b"trusted-original");

        server.abort();
    }
}
