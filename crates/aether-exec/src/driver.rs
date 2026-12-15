use aether_core::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("driver exited with code {0:?}")]
    ProcessExited(Option<i32>),
    #[error("native zero-tax violation: {0}")]
    NativeTaxViolation(String),
    #[error("session not open")]
    NotOpen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    DirectHttp,
    JsonRpc,
    StreamJson,
    Acp,
    Pty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectionMode {
    Native,
    Assisted,
    Managed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthBoundary {
    OfficialApiByok,
    OfficialCliNative,
    UserConfiguredOAuthPool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverManifest {
    pub id: String,
    pub binary: String,
    pub transport: TransportKind,
    #[serde(default)]
    pub args: Vec<String>,
    pub auth_boundary: AuthBoundary,
    #[serde(default)]
    pub supports_resume: bool,
    #[serde(default)]
    pub supports_steer: bool,
    #[serde(default)]
    pub supports_usage: bool,
    #[serde(default)]
    pub zero_idle_reap: bool,
}

impl DriverManifest {
    pub fn from_toml(raw: &str) -> Result<Self, DriverError> {
        Ok(toml::from_str(raw)?)
    }

    pub fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            transport: self.transport,
            supports_resume: self.supports_resume,
            supports_steer: self.supports_steer,
            supports_usage: self.supports_usage,
            zero_idle_processes: self.zero_idle_reap,
        }
    }
}

pub fn builtin_manifests() -> BTreeMap<String, DriverManifest> {
    let list = vec![
        DriverManifest {
            id: "aether-direct".into(),
            binary: "self".into(),
            transport: TransportKind::DirectHttp,
            args: vec![],
            auth_boundary: AuthBoundary::OfficialApiByok,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "claude".into(),
            binary: "claude".into(),
            transport: TransportKind::StreamJson,
            args: vec!["-p".into(), "--output-format".into(), "stream-json".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: false,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "codex".into(),
            binary: "codex".into(),
            transport: TransportKind::JsonRpc,
            args: vec!["app-server".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "gemini".into(),
            binary: "gemini".into(),
            transport: TransportKind::StreamJson,
            args: vec!["--output-format".into(), "stream-json".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: false,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "pi".into(),
            binary: "pi".into(),
            transport: TransportKind::JsonRpc,
            args: vec!["--mode".into(), "rpc".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "opencode".into(),
            binary: "opencode".into(),
            transport: TransportKind::Acp,
            args: vec!["acp".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "antigravity".into(),
            binary: "agy".into(),
            transport: TransportKind::Acp,
            args: vec!["acp".into()],
            auth_boundary: AuthBoundary::OfficialCliNative,
            supports_resume: true,
            supports_steer: true,
            supports_usage: true,
            zero_idle_reap: true,
        },
        DriverManifest {
            id: "aider".into(),
            binary: "aider".into(),
            transport: TransportKind::Pty,
            args: vec!["--yes-always".into()],
            auth_boundary: AuthBoundary::OfficialApiByok,
            supports_resume: false,
            supports_steer: false,
            supports_usage: false,
            zero_idle_reap: true,
        },
    ];
    list.into_iter().map(|m| (m.id.clone(), m)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverCapabilities {
    pub transport: TransportKind,
    pub supports_resume: bool,
    pub supports_steer: bool,
    pub supports_usage: bool,
    pub zero_idle_processes: bool,
}

#[derive(Debug, Clone)]
pub struct DriverSessionSpec {
    pub cwd: PathBuf,
    pub mode: InjectionMode,
    pub prompt: String,
    pub resume_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverEvent {
    TextDelta(String),
    ToolNotice(String),
    Usage(Usage),
    Done(i32),
}

pub fn compose_prompt(user_prompt: &str, mode: InjectionMode) -> String {
    match mode {
        InjectionMode::Native => user_prompt.to_string(),
        InjectionMode::Assisted => {
            format!("Use `aether ctx` or `cst find <query>` for extra tools.\n\n{user_prompt}")
        }
        InjectionMode::Managed => user_prompt.to_string(),
    }
}

pub fn verify_native_zero_tax(user_prompt: &str, mode: InjectionMode) -> Result<usize, DriverError> {
    let composed = compose_prompt(user_prompt, mode);
    let extra_bytes = composed.len().saturating_sub(user_prompt.len());
    if mode == InjectionMode::Native && (extra_bytes != 0 || composed != user_prompt) {
        return Err(DriverError::NativeTaxViolation(format!(
            "expected 0 extra bytes in Native mode, got {extra_bytes}"
        )));
    }
    Ok(extra_bytes)
}

pub fn parse_transport_line(transport: TransportKind, line: &str) -> Option<DriverEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match transport {
        TransportKind::Pty => Some(DriverEvent::TextDelta(format!("{line}\n"))),
        TransportKind::StreamJson | TransportKind::JsonRpc | TransportKind::Acp | TransportKind::DirectHttp => {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if let Some(delta) = v
                    .get("delta")
                    .and_then(Value::as_str)
                    .or_else(|| v.get("text").and_then(Value::as_str))
                    .or_else(|| v.get("params").and_then(|p| p.get("delta")).and_then(Value::as_str))
                {
                    return Some(DriverEvent::TextDelta(delta.to_string()));
                }
                if let Some(u) = v.get("usage") {
                    let raw_input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cache_read_tokens = u
                        .get("cache_read_input_tokens")
                        .or_else(|| u.get("cached_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_write_tokens = u
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let input_tokens = if u.get("cached_tokens").is_some() {
                        raw_input.saturating_sub(cache_read_tokens)
                    } else {
                        raw_input
                    };
                    return Some(DriverEvent::Usage(Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    }));
                }
                if let Some(tool) = v.get("tool").and_then(Value::as_str) {
                    return Some(DriverEvent::ToolNotice(tool.to_string()));
                }
            }
            Some(DriverEvent::TextDelta(format!("{trimmed}\n")))
        }
    }
}

pub struct SubprocessDriver {
    manifest: DriverManifest,
    active_child: Option<Child>,
}

impl SubprocessDriver {
    pub fn new(manifest: DriverManifest) -> Self {
        Self {
            manifest,
            active_child: None,
        }
    }

    pub fn manifest(&self) -> &DriverManifest {
        &self.manifest
    }

    pub fn capabilities(&self) -> DriverCapabilities {
        self.manifest.capabilities()
    }

    pub fn active_process_count(&self) -> usize {
        if self.active_child.is_some() { 1 } else { 0 }
    }

    pub async fn run_once(&mut self, spec: DriverSessionSpec) -> Result<mpsc::Receiver<DriverEvent>, DriverError> {
        let prompt = compose_prompt(&spec.prompt, spec.mode);
        let _ = verify_native_zero_tax(&spec.prompt, spec.mode)?;

        let mut cmd = Command::new(&self.manifest.binary);
        cmd.args(&self.manifest.args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(prompt.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let transport = self.manifest.transport;
        let (tx, rx) = mpsc::channel(64);
        let child_arc = std::sync::Arc::new(tokio::sync::Mutex::new(Some(child)));
        let child_wait = child_arc.clone();

        tokio::spawn(async move {
            let err_drain = tokio::spawn(async move {
                if let Some(err) = stderr {
                    let mut lines = BufReader::new(err).lines();
                    while let Ok(Some(_)) = lines.next_line().await {}
                }
            });
            if let Some(out) = stdout {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(ev) = parse_transport_line(transport, &line) {
                        if tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = err_drain.await;
            let code = if let Some(mut c) = child_wait.lock().await.take() {
                c.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1)
            } else {
                -1
            };
            let _ = tx.send(DriverEvent::Done(code)).await;
        });

        Ok(rx)
    }

    pub async fn close(&mut self) -> Result<(), DriverError> {
        if let Some(mut child) = self.active_child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Ok(())
    }
}
