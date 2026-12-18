use crate::policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("unsafe workspace path for SBPL profile: {0}")]
    UnsafePath(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxConfig {
    #[default]
    Auto,
    MacOsSeatbelt,
    None,
}

pub fn sanitize_sbpl_path(path: &Path) -> Result<String, SandboxError> {
    let s = path.to_string_lossy();
    if s.chars().any(|c| matches!(c, '"' | '\\' | '\n' | '\r' | '\0' | '(' | ')' | ';') || c.is_control()) {
        return Err(SandboxError::UnsafePath(s.into_owned()));
    }
    Ok(s.into_owned())
}

pub fn build_macos_sbpl(workspace: &Path, policy: SandboxPolicy) -> Result<String, SandboxError> {
    build_macos_sbpl_with_vault(workspace, policy, None)
}

pub fn build_macos_sbpl_with_vault(
    workspace: &Path,
    policy: SandboxPolicy,
    vault_dir: Option<&Path>,
) -> Result<String, SandboxError> {
    let ws = sanitize_sbpl_path(workspace)?;
    let ws_canon_path = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let ws_canon = sanitize_sbpl_path(&ws_canon_path)?;
    let mut profile = String::from("(version 1)\n(allow default)\n");

    if let Some(vault) = vault_dir {
        if let Ok(v) = sanitize_sbpl_path(vault) {
            profile.push_str(&format!("(deny file-read* (subpath \"{v}\"))\n"));
            profile.push_str(&format!("(deny file-write* (subpath \"{v}\"))\n"));
        }
        let vault_canon = vault.canonicalize().unwrap_or_else(|_| vault.to_path_buf());
        if vault_canon != vault {
            if let Ok(vc) = sanitize_sbpl_path(&vault_canon) {
                profile.push_str(&format!("(deny file-read* (subpath \"{vc}\"))\n"));
                profile.push_str(&format!("(deny file-write* (subpath \"{vc}\"))\n"));
            }
        }
    }

    match policy {
        SandboxPolicy::FullAccess => Ok(profile),
        SandboxPolicy::ReadOnly => {
            profile.push_str("(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n");
            Ok(profile)
        }
        SandboxPolicy::WorkspaceWrite => {
            let mut allow_ws = format!("(subpath \"{ws}\")");
            if ws_canon != ws {
                allow_ws.push_str(&format!(" (subpath \"{ws_canon}\")"));
            }
            profile.push_str(&format!(
                "(deny file-write*)\n(allow file-write* {allow_ws} (subpath \"/tmp\") (subpath \"/private/tmp\") (literal \"/dev/null\"))\n"
            ));
            let mut deny_bases: Vec<&Path> = vec![workspace];
            if ws_canon_path != workspace {
                deny_bases.push(&ws_canon_path);
            }
            for base in deny_bases {
                if let Ok(aether_dir) = sanitize_sbpl_path(&base.join(".aether")) {
                    profile.push_str(&format!("(deny file-write* (subpath \"{aether_dir}\"))\n"));
                }
                if let Ok(git_hooks) = sanitize_sbpl_path(&base.join(".git").join("hooks")) {
                    profile.push_str(&format!("(deny file-write* (subpath \"{git_hooks}\"))\n"));
                }
                if let Ok(git_config) = sanitize_sbpl_path(&base.join(".git").join("config")) {
                    profile.push_str(&format!("(deny file-write* (literal \"{git_config}\"))\n"));
                }
            }
            Ok(profile)
        }
    }
}

pub fn macos_seatbelt_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        let seatbelt_bin = Path::new("/usr/bin/sandbox-exec");
        if !seatbelt_bin.exists() {
            return false;
        }
        let child = {
            let _lock = crate::supervisor::SPAWN_FD_LOCK.lock().ok();
            Command::new(seatbelt_bin)
                .args(["-p", "(version 1)(allow default)", "/bin/sh", "-c", "true"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        };
        child
            .and_then(|mut c| c.wait())
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}
