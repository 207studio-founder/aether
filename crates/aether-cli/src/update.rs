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

pub const DEFAULT_UPDATE_REPO: &str = "207studio-oss/aether";
const UPDATE_BASE_URL_ENV: &str = "AETHER_UPDATE_BASE_URL";
const MANIFEST_FILENAME: &str = "manifest.json";
const GITHUB_API_BASE: &str = "https://api.github.com";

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
        help = "Reinstall even when the installed binary matches or is ahead of the remote release"
    )]
    pub force: bool,
    #[arg(
        long,
        conflicts_with_all = ["stable", "nightly"],
        help = "Pull a specific GitHub release tag"
    )]
    pub tag: Option<String>,
    #[arg(
        long,
        default_value_t = false,
        conflicts_with = "nightly",
        help = "Pull the latest stable v* GitHub release (default)"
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
    #[serde(default)]
    commit_epoch: Option<u64>,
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

fn semver_cmp(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let parse = |raw: &str| {
        let value = raw.trim();
        semver::Version::parse(value.strip_prefix('v').unwrap_or(value)).ok()
    };
    Some(parse(a)?.cmp_precedence(&parse(b)?))
}

fn parse_rfc3339_epoch(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let is_leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_in_month = [31, if is_leap(year) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if day as usize > days_in_month[(month - 1) as usize] {
        return None;
    }
    let mut days: i64 = 0;
    if year >= 1970 {
        for y in 1970..year {
            days += if is_leap(y) { 366 } else { 365 };
        }
    } else {
        for y in year..1970 {
            days -= if is_leap(y) { 366 } else { 365 };
        }
    }
    for d in days_in_month.iter().take((month - 1) as usize) {
        days += *d as i64;
    }
    days += (day - 1) as i64;
    let total = days * 86_400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;
    (total >= 0).then_some(total as u64)
}

fn remote_commit_epoch(manifest: &ReleaseManifest) -> u64 {
    manifest
        .commit_epoch
        .filter(|epoch| *epoch > 0)
        .unwrap_or_else(|| parse_rfc3339_epoch(&manifest.published_at).unwrap_or(0))
}

enum TagResolution {
    Tag(String),
    NoStableRelease,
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
        "no release binary for target `{target}` in tag `{}` (available: {}; install from source with `cargo install --git https://github.com/207studio-oss/aether aether-cli`)",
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
    github_api_base: &str,
) -> Result<TagResolution, String> {
    if args.nightly {
        return Ok(TagResolution::Tag("nightly".into()));
    }
    if let Some(tag) = &args.tag {
        return Ok(TagResolution::Tag(tag.clone()));
    }
    validate_repo(&args.repo)?;
    let api_url = format!("{github_api_base}/repos/{}/releases/latest", args.repo);
    let resp = client
        .get(&api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("query latest stable release {api_url}: {e}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        return Ok(TagResolution::NoStableRelease);
    }
    if status.as_u16() == 403 || status.as_u16() == 429 {
        return Err(format!(
            "latest stable release lookup was rate-limited ({status}) for {api_url}; retry later or use --nightly for rolling main builds"
        ));
    }
    if !status.is_success() {
        return Err(format!(
            "latest stable release lookup failed ({status}) for {api_url} (use --nightly for rolling main builds)"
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
    if !tag.starts_with('v') || tag.len() == 1 {
        return Err(format!("expected a stable v* release, got `{tag}`"));
    }
    Ok(TagResolution::Tag(tag.to_string()))
}

#[allow(clippy::too_many_arguments)]
async fn run_update_impl(
    args: &UpdateArgs,
    current_version: &str,
    current_hash: &str,
    current_commit_epoch: u64,
    target: &str,
    target_exe: &Path,
    base_override: Option<&str>,
    github_api_base: &str,
    smoke_verify: bool,
) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .user_agent(format!("aether/{current_version} ({current_hash}; {target})"))
        .build()
        .map_err(|e| format!("build update HTTP client: {e}"))?;
    let effective_tag = match resolve_effective_tag(&client, args, github_api_base).await? {
        TagResolution::Tag(tag) => tag,
        TagResolution::NoStableRelease => {
            if args.check {
                return Ok(json!({
                    "status": "no_stable_release",
                    "channel": "stable",
                    "repo": args.repo,
                    "recommended_channel": "nightly",
                    "message": "no stable (v*) release has been published yet; use --nightly for rolling main builds",
                }));
            }
            return Err(format!(
                "no stable (v*) release has been published yet for {}; run `aether update --nightly` for rolling main builds",
                args.repo
            ));
        }
    };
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

    if manifest.tag != effective_tag {
        return Err(format!(
            "expected tag {effective_tag}, got {}",
            manifest.tag
        ));
    }
    let order = semver_cmp(&manifest.version, current_version)
        .ok_or_else(|| format!("invalid release version: {}", manifest.version))?;
    let up_to_date = order.is_eq()
        && !current_hash.is_empty()
        && current_hash != "unknown"
        && manifest.git_hash == current_hash;
    if up_to_date && (args.check || !args.force) {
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

    if args.check || !args.force {
        let remote_epoch = remote_commit_epoch(&manifest);
        let is_downgrade = order.is_lt()
            || (order.is_eq() && remote_epoch > 0 && current_commit_epoch > remote_epoch);
        if is_downgrade {
            let hint = if !args.stable && !args.nightly && args.tag.is_none() {
                ". For rolling main builds, run `aether update --nightly`"
            } else {
                ""
            };
            if args.check {
                return Ok(json!({
                    "status": "local_ahead",
                    "downgrade": true,
                    "tag": manifest.tag,
                    "current_version": current_version,
                    "current_hash": current_hash,
                    "current_commit_epoch": current_commit_epoch,
                    "remote_version": manifest.version,
                    "remote_hash": manifest.git_hash,
                    "remote_commit_epoch": remote_epoch,
                    "target": resolved_target,
                    "path": target_exe.display().to_string(),
                    "message": format!(
                        "local build {current_version} ({current_hash}) is newer than remote {} ({}); pass --force to downgrade{hint}",
                        manifest.version, manifest.git_hash
                    ),
                }));
            }
            return Err(format!(
                "refusing to downgrade local build {current_version} ({current_hash}) to older remote {} ({}); pass --force to override{hint}",
                manifest.version, manifest.git_hash
            ));
        }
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
    let current_commit_epoch: u64 = env!("AETHER_GIT_COMMIT_EPOCH").parse().unwrap_or(0);
    let result = run_update_impl(
        &args,
        env!("CARGO_PKG_VERSION"),
        env!("AETHER_GIT_HASH"),
        current_commit_epoch,
        env!("AETHER_TARGET"),
        &current_exe,
        base_override.as_deref(),
        GITHUB_API_BASE,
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
            println!("rerun without --check to install this release");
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
        "local_ahead" => {
            println!(
                "{}",
                result["message"].as_str().unwrap_or(
                    "local build is newer than the remote release; pass --force to downgrade"
                )
            );
        }
        "no_stable_release" => {
            println!(
                "{}",
                result["message"]
                    .as_str()
                    .unwrap_or("no stable (v*) release has been published yet")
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
        latest_release_json: Option<String>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let asset_hits = Arc::new(AtomicUsize::new(0));
        let asset_hits_bg = Arc::clone(&asset_hits);
        let handle = tokio::spawn(async move {
            loop {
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
                    .unwrap_or("/")
                    .to_string();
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
                } else if path.contains("/releases/latest") {
                    match &latest_release_json {
                        Some(body) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(body.as_bytes()).await;
                        }
                        None => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    }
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

    fn default_args() -> UpdateArgs {
        UpdateArgs {
            check: false,
            force: false,
            tag: None,
            stable: false,
            nightly: false,
            repo: DEFAULT_UPDATE_REPO.into(),
            json: false,
        }
    }

    fn nightly_args() -> UpdateArgs {
        UpdateArgs {
            nightly: true,
            ..default_args()
        }
    }

    #[test]
    fn validators_reject_traversal_and_insecure_urls() {
        assert!(validate_repo("207studio-oss/aether").is_ok());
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

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-aarch64-apple-darwin".into(),
            payload,
            None,
        )
        .await;

        let same = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "abc1234",
            0,
            "aarch64-apple-darwin",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(same["status"], "up_to_date");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let mut check_args = nightly_args();
        check_args.check = true;
        let avail = run_update_impl(
            &check_args,
            "0.1.0",
            "old0000",
            0,
            "aarch64-apple-darwin",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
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
            None,
        )
        .await;

        let res = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "old1111",
            0,
            "x86_64-pc-windows-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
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
            None,
        )
        .await;

        let err = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "old1111",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "{err}");
        assert_eq!(fs::read(&target_exe).unwrap(), b"trusted-original");

        server.abort();
    }

    #[tokio::test]
    async fn normal_forward_upgrade_with_lower_local_semver_and_epoch_still_succeeds() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let payload = b"upgraded-binary".to_vec();
        let digest = sha256_hex(&payload);
        let manifest = json!({
            "tag": "nightly",
            "version": "0.2.0",
            "git_hash": "newhash1",
            "commit_epoch": 2_000_000,
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": digest
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            payload.clone(),
            None,
        )
        .await;

        let res = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "oldhash0",
            1_000_000,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "updated");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&target_exe).unwrap(), payload);

        server.abort();
    }

    #[tokio::test]
    async fn downgrade_blocked_by_higher_local_semver_in_check_and_install_modes() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"local-ahead-binary").unwrap();
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "remoteold",
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": "0".repeat(64)
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            b"irrelevant".to_vec(),
            None,
        )
        .await;

        let mut check_args = nightly_args();
        check_args.check = true;
        let checked = run_update_impl(
            &check_args,
            "0.2.0",
            "localnew",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(checked["status"], "local_ahead");
        assert_eq!(checked["downgrade"], true);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let err = run_update_impl(
            &nightly_args(),
            "0.2.0",
            "localnew",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("refusing to downgrade"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&target_exe).unwrap(), b"local-ahead-binary");

        server.abort();
    }

    #[tokio::test]
    async fn downgrade_blocked_by_newer_local_commit_epoch_with_same_semver() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"local-ahead-binary").unwrap();
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "remoteold",
            "commit_epoch": 1_000_000,
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": "0".repeat(64)
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            b"irrelevant".to_vec(),
            None,
        )
        .await;

        let mut check_args = nightly_args();
        check_args.check = true;
        let checked = run_update_impl(
            &check_args,
            "0.1.0",
            "localnew",
            2_000_000,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(checked["status"], "local_ahead");
        assert_eq!(checked["current_commit_epoch"], 2_000_000);
        assert_eq!(checked["remote_commit_epoch"], 1_000_000);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let err = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "localnew",
            2_000_000,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("refusing to downgrade"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        server.abort();
    }

    #[tokio::test]
    async fn downgrade_blocked_via_published_at_fallback_when_commit_epoch_absent() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"local-ahead-binary").unwrap();
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "remoteold",
            "published_at": "2020-01-01T00:00:00Z",
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": "0".repeat(64)
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            b"irrelevant".to_vec(),
            None,
        )
        .await;

        let mut check_args = nightly_args();
        check_args.check = true;
        let checked = run_update_impl(
            &check_args,
            "0.1.0",
            "localnew",
            2_000_000_000,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(checked["status"], "local_ahead");
        assert_eq!(checked["remote_commit_epoch"], 1_577_836_800);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let err = run_update_impl(
            &nightly_args(),
            "0.1.0",
            "localnew",
            2_000_000_000,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("refusing to downgrade"), "{err}");

        server.abort();
    }

    #[tokio::test]
    async fn force_overrides_downgrade_guard_and_completes_update() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"local-ahead-binary").unwrap();
        let payload = b"forced-downgrade-binary".to_vec();
        let digest = sha256_hex(&payload);
        let manifest = json!({
            "tag": "nightly",
            "version": "0.1.0",
            "git_hash": "remoteold",
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": digest
                }
            }
        })
        .to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            payload.clone(),
            None,
        )
        .await;

        let mut force_args = nightly_args();
        force_args.force = true;
        let res = run_update_impl(
            &force_args,
            "0.2.0",
            "localnew",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            GITHUB_API_BASE,
            false,
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "updated");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&target_exe).unwrap(), payload);

        server.abort();
    }

    #[tokio::test]
    async fn stable_check_on_404_reports_no_stable_release_without_download() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let (base, hits, server) = spawn_mock_release_server(
            String::new(),
            "aether-x86_64-unknown-linux-gnu".into(),
            Vec::new(),
            None,
        )
        .await;

        let mut args = default_args();
        args.stable = true;
        args.check = true;
        let res = run_update_impl(
            &args,
            "0.1.0",
            "abc1234",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            None,
            &base,
            false,
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "no_stable_release");
        assert_eq!(res["channel"], "stable");
        assert_eq!(res["recommended_channel"], "nightly");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        server.abort();
    }

    #[tokio::test]
    async fn stable_install_on_404_fails_closed_without_download() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let (base, hits, server) = spawn_mock_release_server(
            String::new(),
            "aether-x86_64-unknown-linux-gnu".into(),
            Vec::new(),
            None,
        )
        .await;

        let mut args = default_args();
        args.stable = true;
        let err = run_update_impl(
            &args,
            "0.1.0",
            "abc1234",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            None,
            &base,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.contains("no stable (v*) release has been published yet"), "{err}");
        assert!(err.contains("--nightly"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&target_exe).unwrap(), b"old-binary");

        server.abort();
    }

    #[tokio::test]
    async fn default_channel_rejects_non_version_tags() {
        let (base, _, server) = spawn_mock_release_server(
            String::new(),
            String::new(),
            Vec::new(),
            Some(json!({"tag_name": "nightly"}).to_string()),
        )
        .await;
        let result = resolve_effective_tag(&reqwest::Client::new(), &default_args(), &base).await;
        assert!(matches!(result, Err(e) if e.contains("stable v*")));
        server.abort();
    }

    #[tokio::test]
    async fn default_channel_on_200_resolves_tag_name_and_installs_from_manifest() {
        let dir = tempdir().unwrap();
        let target_exe = dir.path().join("aether");
        fs::write(&target_exe, b"old-binary").unwrap();
        let payload = b"stable-release-binary".to_vec();
        let digest = sha256_hex(&payload);
        let manifest = json!({
            "tag": "v0.2.0",
            "version": "0.2.0",
            "git_hash": "stablehash",
            "assets": {
                "x86_64-unknown-linux-gnu": {
                    "name": "aether-x86_64-unknown-linux-gnu",
                    "sha256": digest
                }
            }
        })
        .to_string();
        let latest_release_json = json!({ "tag_name": "v0.2.0" }).to_string();

        let (base, hits, server) = spawn_mock_release_server(
            manifest,
            "aether-x86_64-unknown-linux-gnu".into(),
            payload.clone(),
            Some(latest_release_json),
        )
        .await;

        let args = default_args();
        let res = run_update_impl(
            &args,
            "0.1.0",
            "abc1234",
            0,
            "x86_64-unknown-linux-gnu",
            &target_exe,
            Some(&base),
            &base,
            false,
        )
        .await
        .unwrap();
        assert_eq!(res["status"], "updated");
        assert_eq!(res["tag"], "v0.2.0");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(&target_exe).unwrap(), payload);

        server.abort();
    }

    #[tokio::test]
    async fn channel_switches_preserve_check_status_and_require_force_to_install_older_builds() {
        let target = "aarch64-apple-darwin";
        let name = format!("aether-{target}");
        for (tag, channel, version, epoch, published, expected) in [
            ("v0.9.0", "default", "0.9.0", None, "", "local_ahead"),
            ("v1.0.0", "stable", "1.0.0", Some(99), "", "local_ahead"),
            (
                "nightly",
                "nightly",
                "1.0.0-rc.10",
                Some(200),
                "",
                "local_ahead",
            ),
            ("pinned", "tag", "1.0.0", Some(100), "", "update_available"),
            ("pinned", "tag", "1.0.0", None, "", "update_available"),
            (
                "nightly",
                "nightly",
                "1.0.0",
                Some(0),
                "1970-01-01T00:00:50Z",
                "local_ahead",
            ),
            ("v1.1.0", "stable", "1.1.0", Some(1), "", "update_available"),
            ("pinned", "tag", "0.9.0", None, "", "local_ahead"),
        ] {
            let dir = tempdir().unwrap();
            let exe = dir.path().join("aether");
            fs::write(&exe, b"old").unwrap();
            let manifest = json!({
                "tag": tag, "version": version, "git_hash": "remote",
                "commit_epoch": epoch, "published_at": published,
                "assets": {(target): {"name": name, "sha256": sha256_hex(b"new")}}
            });
            let (base, hits, server) = spawn_mock_release_server(
                manifest.to_string(),
                name.clone(),
                b"new".to_vec(),
                matches!(channel, "stable" | "default").then(|| json!({"tag_name": tag}).to_string()),
            )
            .await;
            let run = async |check, force| {
                let args = UpdateArgs {
                    check,
                    force,
                    stable: channel == "stable",
                    nightly: channel == "nightly",
                    tag: (channel == "tag").then(|| tag.into()),
                    ..default_args()
                };
                run_update_impl(
                    &args,
                    "1.0.0",
                    "local",
                    100,
                    target,
                    &exe,
                    Some(&base),
                    &base,
                    false,
                )
                .await
            };
            for force in [false, true] {
                let result = run(true, force).await.unwrap();
                assert_eq!(result["status"], expected);
                assert_eq!(result["tag"], tag);
                if expected == "local_ahead" {
                    let message = result["message"].as_str().unwrap();
                    assert_eq!(message.contains("--nightly"), channel == "default");
                }
            }
            if expected == "local_ahead" {
                let error = run(false, false).await.unwrap_err();
                assert!(error.contains("--force"));
                assert_eq!(error.contains("--nightly"), channel == "default");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            assert_eq!(fs::read(&exe).unwrap(), b"old");
            assert_eq!(
                run(false, expected == "local_ahead").await.unwrap()["status"],
                "updated"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }

    #[test]
    fn semver_and_rfc3339_parsing_behave_as_expected() {
        assert_eq!(semver_cmp("0.1.0", "0.2.0"), Some(std::cmp::Ordering::Less));
        assert_eq!(semver_cmp("0.2.0", "0.1.0"), Some(std::cmp::Ordering::Greater));
        assert_eq!(semver_cmp("v0.1.0", "0.1.0"), Some(std::cmp::Ordering::Equal));
        assert_eq!(semver_cmp("0.1.0", "0.1.0-beta"), Some(std::cmp::Ordering::Greater));
        assert_eq!(semver_cmp("0.1.0-alpha", "0.1.0-beta"), Some(std::cmp::Ordering::Less));
        assert_eq!(semver_cmp("1.0.0-rc.10", "1.0.0-rc.2"), Some(std::cmp::Ordering::Greater));
        assert_eq!(semver_cmp("1.0.0+nightly", "1.0.0"), Some(std::cmp::Ordering::Equal));
        assert_eq!(semver_cmp("not-a-version", "0.1.0"), None);

        assert_eq!(parse_rfc3339_epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_epoch("2020-01-01T00:00:00Z"), Some(1_577_836_800));
        assert_eq!(parse_rfc3339_epoch("not-a-timestamp"), None);
    }
}
