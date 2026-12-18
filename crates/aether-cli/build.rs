use std::path::Path;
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

fn emit_git_rerun_hints() {
    let Ok(out) = Command::new("git").args(["rev-parse", "--git-dir"]).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let git_dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if git_dir.is_empty() {
        return;
    }
    let head = Path::new(&git_dir).join("HEAD");
    if head.exists() {
        println!("cargo:rerun-if-changed={}", head.display());
        if let Ok(content) = std::fs::read_to_string(&head) {
            if let Some(rel) = content.trim().strip_prefix("ref: ") {
                let ref_path = Path::new(&git_dir).join(rel.trim());
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }
}

fn main() {
    emit_git_rerun_hints();
    println!("cargo:rustc-env=AETHER_GIT_HASH={}", git_short_hash());
}
