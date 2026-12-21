use crate::policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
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
    build_macos_sbpl_scoped(workspace, policy, vault_dir, None)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub fn readonly_scratch_is_isolated(
    workspace: &Path,
    vault_dir: Option<&Path>,
    scratch: &Path,
) -> bool {
    if !scratch.is_absolute() || sanitize_sbpl_path(scratch).is_err() {
        return false;
    }
    let real_dir = scratch
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_dir());
    if !real_dir || scratch.canonicalize().ok().as_deref() != Some(scratch) {
        return false;
    }
    let mut protected: Vec<PathBuf> = vec![workspace.to_path_buf(), canonical_or_self(workspace)];
    if let Some(vault) = vault_dir {
        protected.push(vault.to_path_buf());
        protected.push(canonical_or_self(vault));
    }
    protected
        .iter()
        .all(|guarded| !paths_overlap(scratch, guarded))
}

pub(crate) fn build_macos_sbpl_scoped(
    workspace: &Path,
    policy: SandboxPolicy,
    vault_dir: Option<&Path>,
    scratch: Option<&Path>,
) -> Result<String, SandboxError> {
    build_macos_sbpl_operator(workspace, policy, vault_dir, scratch, &[], None)
}

pub(crate) fn build_macos_sbpl_operator(
    workspace: &Path,
    policy: SandboxPolicy,
    vault_dir: Option<&Path>,
    scratch: Option<&Path>,
    read_roots: &[PathBuf],
    write_scratch: Option<&Path>,
) -> Result<String, SandboxError> {
    build_macos_sbpl_with_extras(
        workspace,
        policy,
        vault_dir,
        scratch,
        read_roots,
        write_scratch,
        &[],
    )
}

pub fn build_macos_sbpl_with_extras(
    workspace: &Path,
    policy: SandboxPolicy,
    vault_dir: Option<&Path>,
    scratch: Option<&Path>,
    read_roots: &[PathBuf],
    write_scratch: Option<&Path>,
    extra_write_dirs: &[PathBuf],
) -> Result<String, SandboxError> {
    let ws = sanitize_sbpl_path(workspace)?;
    let ws_canon_path = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let ws_canon = sanitize_sbpl_path(&ws_canon_path)?;
    let mut operator_allow = match write_scratch {
        Some(dir) => format!(" (subpath \"{}\")", sanitize_sbpl_path(dir)?),
        None => String::new(),
    };
    for extra in extra_write_dirs {
        let canon = extra.canonicalize().unwrap_or_else(|_| extra.clone());
        if readonly_scratch_is_isolated(workspace, vault_dir, &canon) {
            if let Ok(raw) = sanitize_sbpl_path(&canon) {
                operator_allow.push_str(&format!(" (subpath \"{raw}\")"));
            }
        }
    }
    let mut read_root_denies = String::new();
    for root in read_roots {
        let r = sanitize_sbpl_path(root)?;
        read_root_denies.push_str(&format!("(deny file-write* (subpath \"{r}\"))\n"));
    }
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
        SandboxPolicy::FullAccess => {
            profile.push_str("(allow process-exec (with no-sandbox) (literal \"/bin/ps\"))\n");
            profile.push_str(&read_root_denies);
            Ok(profile)
        }
        SandboxPolicy::ReadOnly => {
            let mut allow = String::from("(literal \"/dev/null\")");
            let mut pin: Option<String> = None;
            if let Some(dir) = scratch.filter(|s| readonly_scratch_is_isolated(workspace, vault_dir, s)) {
                let raw = sanitize_sbpl_path(dir)?;
                allow.push_str(&format!(" (subpath \"{raw}\")"));
                pin = Some(raw);
            }
            allow.push_str(&operator_allow);
            profile.push_str(&format!("(deny file-write*)\n(allow file-write* {allow})\n"));
            if let Some(raw) = pin {
                profile.push_str(&format!("(deny file-write* (literal \"{raw}\"))\n"));
            }
            profile.push_str(&read_root_denies);
            Ok(profile)
        }
        SandboxPolicy::WorkspaceWrite => {
            let mut allow_ws = format!("(subpath \"{ws}\")");
            if ws_canon != ws {
                allow_ws.push_str(&format!(" (subpath \"{ws_canon}\")"));
            }
            allow_ws.push_str(&operator_allow);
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
            profile.push_str(&read_root_denies);
            Ok(profile)
        }
    }
}

pub fn effective_capability_line(
    policy: SandboxPolicy,
    sandbox: SandboxConfig,
    seatbelt_available: bool,
    read_roots: usize,
    write_scratch: Option<&Path>,
) -> String {
    let policy_name = match policy {
        SandboxPolicy::ReadOnly => "read-only",
        SandboxPolicy::WorkspaceWrite => "workspace-write",
        SandboxPolicy::FullAccess => "full-access",
    };
    let seatbelt_on = cfg!(target_os = "macos")
        && seatbelt_available
        && matches!(sandbox, SandboxConfig::Auto | SandboxConfig::MacOsSeatbelt);
    let enforcement = if seatbelt_on {
        match policy {
            SandboxPolicy::FullAccess => "Seatbelt vault guard only",
            _ => "Seatbelt enforced",
        }
    } else if sandbox == SandboxConfig::MacOsSeatbelt {
        "Seatbelt unavailable · strict mode refuses exec"
    } else {
        match policy {
            SandboxPolicy::ReadOnly => "command filtering only · no OS isolation",
            SandboxPolicy::WorkspaceWrite => "path checks + destructive-command filter only · no OS isolation",
            SandboxPolicy::FullAccess => "no OS isolation",
        }
    };
    let mut line = format!("{policy_name} · {enforcement}");
    if read_roots > 0 {
        line.push_str(&format!(" · read-roots={read_roots}"));
    }
    if let Some(dir) = write_scratch {
        line.push_str(&format!(" · write-scratch={}", dir.display()));
    }
    line
}

#[cfg(unix)]
pub static SPAWN_FD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn macos_seatbelt_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        let seatbelt_bin = Path::new("/usr/bin/sandbox-exec");
        if !seatbelt_bin.exists() {
            return false;
        }
        let child = {
            let _lock = SPAWN_FD_LOCK.lock().ok();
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
