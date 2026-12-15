use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const HOOK_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Error)]
pub enum HookError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("hook blocked execution: {0}")]
    Blocked(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub pre_tool: Vec<String>,
    #[serde(default)]
    pub post_tool: Vec<String>,
}

pub struct HookRunner {
    config: HooksConfig,
}

impl HookRunner {
    pub fn disabled() -> Self {
        Self {
            config: HooksConfig::default(),
        }
    }

    pub fn load_from_workspace(workspace: &Path, trust_workspace_hooks: bool) -> Result<Self, HookError> {
        if !trust_workspace_hooks {
            return Ok(Self::disabled());
        }
        let path = workspace.join(".aether").join("hooks.toml");
        if !path.exists() {
            return Ok(Self::disabled());
        }
        let raw = fs::read_to_string(path)?;
        let config: HooksConfig = toml::from_str(&raw)?;
        Ok(Self { config })
    }

    pub fn from_config(config: HooksConfig) -> Self {
        Self { config }
    }

    pub async fn run_pre(&self, payload: &serde_json::Value) -> Result<(), HookError> {
        Self::run_list(&self.config.pre_tool, payload).await
    }

    pub async fn run_post(&self, payload: &serde_json::Value) -> Result<(), HookError> {
        Self::run_list(&self.config.post_tool, payload).await
    }

    async fn run_list(cmds: &[String], payload: &serde_json::Value) -> Result<(), HookError> {
        if cmds.is_empty() {
            return Ok(());
        }
        let json_bytes = serde_json::to_vec(payload).unwrap_or_default();
        for cmd in cmds {
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&json_bytes).await;
            }
            let output = tokio::time::timeout(
                Duration::from_secs(HOOK_TIMEOUT_SECS),
                child.wait_with_output(),
            )
            .await
            .map_err(|_| HookError::Blocked(format!("hook timed out after {HOOK_TIMEOUT_SECS}s: {cmd}")))??;

            match output.status.code() {
                Some(0) => continue,
                Some(2) => {
                    let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    return Err(HookError::Blocked(if msg.is_empty() {
                        format!("blocked by hook: {cmd}")
                    } else {
                        msg
                    }));
                }
                code => {
                    let msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    return Err(HookError::Blocked(format!(
                        "hook exited with {:?}: {}",
                        code, msg
                    )));
                }
            }
        }
        Ok(())
    }
}
