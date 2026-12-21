use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const STATUS_SUFFIX: &str = ".exec-status.json";

static STATUS_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecPhase {
    Running,
    Draining,
    Reaping,
}

impl ExecPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecPhase::Running => "running",
            ExecPhase::Draining => "draining",
            ExecPhase::Reaping => "reaping",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecStatusRecord {
    pub cmd_key: String,
    pub phase: ExecPhase,
    pub started_unix_ms: u64,
    pub last_output_unix_ms: Option<u64>,
}

pub fn exec_cmd_key(cmd: &str) -> String {
    blake3::hash(cmd.as_bytes()).to_hex()[..16].to_string()
}

pub fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub struct ExecStatusFile {
    path: PathBuf,
    record: ExecStatusRecord,
}

impl ExecStatusFile {
    pub fn start(dir: &Path, cmd: &str) -> Option<Self> {
        if !dir.is_dir() {
            return None;
        }
        let seq = STATUS_SEQ.fetch_add(1, Ordering::Relaxed);
        let file = Self {
            path: dir.join(format!("{}-{seq}{STATUS_SUFFIX}", std::process::id())),
            record: ExecStatusRecord {
                cmd_key: exec_cmd_key(cmd),
                phase: ExecPhase::Running,
                started_unix_ms: unix_ms_now(),
                last_output_unix_ms: None,
            },
        };
        file.write();
        Some(file)
    }

    fn set_phase(&mut self, phase: ExecPhase) {
        if self.record.phase != phase {
            self.record.phase = phase;
            self.write();
        }
    }

    pub fn note_output_at(&mut self, unix_ms: u64) {
        if unix_ms > 0 && self.record.last_output_unix_ms != Some(unix_ms) {
            self.record.last_output_unix_ms = Some(unix_ms);
            self.write();
        }
    }

    fn write(&self) {
        let Ok(body) = serde_json::to_vec(&self.record) else {
            return;
        };
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}

impl Drop for ExecStatusFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn mark_phase(status: &mut Option<ExecStatusFile>, phase: ExecPhase) {
    if let Some(file) = status.as_mut() {
        file.set_phase(phase);
    }
}
