use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelScope {
    NoSubprocess,
    ProcessTree,
    DirectChildAndPinnedPgid,
}

impl CancelScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoSubprocess => "no_subprocess",
            Self::ProcessTree => "process_tree",
            Self::DirectChildAndPinnedPgid => "direct_child_and_pinned_pgid",
        }
    }

    pub fn full_tree_verified(self) -> bool {
        matches!(self, Self::NoSubprocess | Self::ProcessTree)
    }

    pub fn after_reap() -> Self {
        if cfg!(windows) {
            Self::ProcessTree
        } else {
            Self::DirectChildAndPinnedPgid
        }
    }
}

impl std::fmt::Display for CancelScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSubprocess => f.write_str("cancelled before subprocess launch"),
            Self::ProcessTree => f.write_str("full process tree verified terminated"),
            Self::DirectChildAndPinnedPgid => f.write_str(
                "direct child reaped, pinned PGID signaled, stdio EOF verified; detached setsid descendants unverified",
            ),
        }
    }
}

#[derive(Debug, Error)]
pub enum HookError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("hook blocked execution: {0}")]
    Blocked(String),
    #[error("hook cancelled ({0})")]
    Cancelled(CancelScope),
    #[error("hook cancellation unconfirmed: {0}")]
    CancelUnconfirmed(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub pre_tool: Vec<String>,
    #[serde(default)]
    pub post_tool: Vec<String>,
}

impl HooksConfig {
    pub fn load_from_workspace(
        workspace: &Path,
        trust_workspace_hooks: bool,
    ) -> Result<Option<Self>, HookError> {
        if !trust_workspace_hooks {
            return Ok(None);
        }
        let path = workspace.join(".aether").join("hooks.toml");
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)?;
        Ok(Some(toml::from_str(&raw)?))
    }
}
