use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPolicy {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("path escapes workspace boundary: {0}")]
    PathEscape(String),
    #[error("protected harness/git control path denied: {0}")]
    ProtectedPath(String),
    #[error("write operation denied under ReadOnly policy: {0}")]
    ReadOnlyViolation(String),
    #[error("blocked destructive shell command: {0}")]
    BlockedCommand(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct PolicyGate {
    workspace: PathBuf,
    policy: SandboxPolicy,
}

impl PolicyGate {
    pub fn new(workspace: impl AsRef<Path>, policy: SandboxPolicy) -> Self {
        let raw = workspace.as_ref();
        let canonical = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());
        Self {
            workspace: canonical,
            policy,
        }
    }

    pub fn policy(&self) -> SandboxPolicy {
        self.policy
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn resolve_path(&self, rel_or_abs: &str, is_write: bool) -> Result<PathBuf, PolicyError> {
        if is_write && self.policy == SandboxPolicy::ReadOnly {
            return Err(PolicyError::ReadOnlyViolation(rel_or_abs.to_string()));
        }

        let candidate = Path::new(rel_or_abs);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace.join(candidate)
        };

        if self.policy == SandboxPolicy::FullAccess {
            return Ok(joined);
        }

        let normalized = normalize_lexically(&joined);
        let resolved = if let Ok(canon_existing) = joined.canonicalize() {
            if !canon_existing.starts_with(&self.workspace) {
                return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
            }
            canon_existing
        } else {
            let mut ancestor = normalized.parent();
            let mut found = None;
            while let Some(p) = ancestor {
                if p.exists() {
                    let canon_parent = p.canonicalize()?;
                    if !canon_parent.starts_with(&self.workspace) {
                        return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
                    }
                    let tail = normalized.strip_prefix(p).unwrap_or_else(|_| Path::new(""));
                    found = Some(canon_parent.join(tail));
                    break;
                }
                ancestor = p.parent();
            }
            match found {
                Some(p) => p,
                None => {
                    if !normalized.starts_with(&self.workspace) {
                        return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
                    }
                    normalized
                }
            }
        };

        if is_write {
            if let Ok(rel) = resolved.strip_prefix(&self.workspace) {
                if is_protected_rel_path(rel) {
                    return Err(PolicyError::ProtectedPath(rel_or_abs.to_string()));
                }
            }
        }

        Ok(resolved)
    }

    pub fn check_shell(&self, cmd: &str) -> Result<(), PolicyError> {
        let lower = cmd.to_ascii_lowercase();
        let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
        let blocked_patterns = [
            "rm -rf /",
            "rm -rf /*",
            "rm -fr /",
            "rm -r -f /",
            ":(){:|:&};:",
            ":(){ :|:& };:",
            "mkfs.",
            "dd if=/dev/zero of=/dev/",
            ">/dev/sda",
            "> /dev/sda",
            "shutdown -h",
        ];
        for pat in blocked_patterns {
            if compact.contains(pat) {
                return Err(PolicyError::BlockedCommand(pat.to_string()));
            }
        }
        if self.policy == SandboxPolicy::ReadOnly && has_shell_mutation_tokens(&compact) {
            return Err(PolicyError::ReadOnlyViolation(cmd.to_string()));
        }
        Ok(())
    }
}

pub fn is_mutating_shell_cmd(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    has_shell_mutation_tokens(&compact)
}

fn has_shell_mutation_tokens(compact: &str) -> bool {
    let stripped_devnull = compact
        .replace("2>/dev/null", "")
        .replace(">/dev/null", "")
        .replace("2> /dev/null", "")
        .replace("> /dev/null", "");
    if stripped_devnull.contains('>') {
        return true;
    }
    let padded = format!(" {stripped_devnull} ");
    let mutating_words = [
        " rm ", " mv ", " cp ", " mkdir ", " touch ", " tee ", " ln ", " chmod ", " chown ",
        " git commit", " git push", " git checkout", " git reset", " git apply", " patch ",
        " apply_patch ", " install ", " sed -i", " dd ", " truncate ", " python", " python3",
        " perl ", " ruby ", " node ", "cargo build", "cargo test", "cargo fmt", "cargo fix",
    ];
    mutating_words.iter().any(|tok| padded.contains(tok))
}

fn is_protected_rel_path(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if comps.first().map(String::as_str) == Some(".aether") {
        return true;
    }
    if comps.first().map(String::as_str) == Some(".git") {
        if let Some(second) = comps.get(1).map(String::as_str) {
            return second == "hooks" || second == "config";
        }
    }
    false
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut stack = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.iter().collect()
}
