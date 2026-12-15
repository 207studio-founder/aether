use crate::policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::path::Path;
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
    let mut profile = String::from("(version 1)\n(allow default)\n");

    if let Some(vault) = vault_dir {
        if let Ok(v) = sanitize_sbpl_path(vault) {
            profile.push_str(&format!("(deny file-read* (subpath \"{v}\"))\n"));
        }
    }

    match policy {
        SandboxPolicy::FullAccess => Ok(profile),
        SandboxPolicy::ReadOnly => {
            profile.push_str("(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n");
            Ok(profile)
        }
        SandboxPolicy::WorkspaceWrite => {
            profile.push_str(&format!(
                "(deny file-write*)\n(allow file-write* (subpath \"{ws}\") (subpath \"/tmp\") (subpath \"/private/tmp\") (literal \"/dev/null\"))\n"
            ));
            if let Ok(aether_dir) = sanitize_sbpl_path(&workspace.join(".aether")) {
                profile.push_str(&format!("(deny file-write* (subpath \"{aether_dir}\"))\n"));
            }
            if let Ok(git_hooks) = sanitize_sbpl_path(&workspace.join(".git").join("hooks")) {
                profile.push_str(&format!("(deny file-write* (subpath \"{git_hooks}\"))\n"));
            }
            Ok(profile)
        }
    }
}

pub fn macos_seatbelt_available() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let seatbelt_bin = Path::new("/usr/bin/sandbox-exec");
    if !seatbelt_bin.exists() {
        return false;
    }
    Command::new(seatbelt_bin)
        .args(["-p", "(version 1)(allow default)", "/bin/sh", "-c", "true"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}
