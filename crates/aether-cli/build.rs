use std::path::PathBuf;
use std::process::Command;

fn git_short_hash() -> String {
    Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn git_full_commit() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn git_commit_epoch() -> String {
    Command::new("git")
        .args(["show", "-s", "--format=%ct", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0".to_string())
}

fn git_path(rel: &str) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--git-path", rel])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn emit_git_rerun_hints() {
    let Some(head) = git_path("HEAD") else {
        return;
    };
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(content) = std::fs::read_to_string(&head) {
            if let Some(rel) = content.trim().strip_prefix("ref: ") {
                if let Some(ref_path) = git_path(rel.trim()) {
                    if ref_path.exists() {
                        println!("cargo:rerun-if-changed={}", ref_path.display());
                    }
                }
            }
        }
    }
    if let Some(packed) = git_path("packed-refs") {
        if packed.exists() {
            println!("cargo:rerun-if-changed={}", packed.display());
        }
    }
}

fn main() {
    emit_git_rerun_hints();
    println!("cargo:rustc-env=AETHER_GIT_HASH={}", git_short_hash());
    println!("cargo:rustc-env=AETHER_GIT_COMMIT={}", git_full_commit());
    println!("cargo:rustc-env=AETHER_GIT_COMMIT_EPOCH={}", git_commit_epoch());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=AETHER_TARGET={target}");
}
