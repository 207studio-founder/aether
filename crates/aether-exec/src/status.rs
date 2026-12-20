use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const EXEC_STATUS_DIR_ENV: &str = "AETHER_EXEC_STATUS_DIR";
const STATUS_SUFFIX: &str = ".exec-status.json";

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

pub fn read_exec_statuses(dir: &Path) -> Vec<ExecStatusRecord> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(STATUS_SUFFIX))
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|raw| serde_json::from_slice(&raw).ok())
        .collect()
}

pub(crate) struct ExecStatusFile {
    path: PathBuf,
    record: ExecStatusRecord,
}

impl ExecStatusFile {
    pub(crate) fn start(dir: &Path, cmd: &str) -> Option<Self> {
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

    pub(crate) fn set_phase(&mut self, phase: ExecPhase) {
        if self.record.phase != phase {
            self.record.phase = phase;
            self.write();
        }
    }

    pub(crate) fn note_output_at(&mut self, unix_ms: u64) {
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

pub(crate) fn mark_phase(status: &mut Option<ExecStatusFile>, phase: ExecPhase) {
    if let Some(file) = status.as_mut() {
        file.set_phase(phase);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_file_tracks_phase_and_output_then_disappears() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ExecStatusFile::start(&dir.path().join("missing"), "x").is_none());
        let mut file = ExecStatusFile::start(dir.path(), "cargo test").unwrap();
        std::fs::write(dir.path().join("junk.exec-status.json"), "not json").unwrap();
        std::fs::write(dir.path().join("other.txt"), "{}").unwrap();
        let first = read_exec_statuses(dir.path());
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].cmd_key, exec_cmd_key("cargo test"));
        assert_ne!(first[0].cmd_key, exec_cmd_key("cargo test "));
        assert_eq!(first[0].phase, ExecPhase::Running);
        assert_eq!(first[0].last_output_unix_ms, None);
        file.note_output_at(42);
        mark_phase(&mut Some(file), ExecPhase::Draining);
        assert!(read_exec_statuses(dir.path()).is_empty());
        let mut kept = Some(ExecStatusFile::start(dir.path(), "make").unwrap());
        kept.as_mut().unwrap().note_output_at(7);
        mark_phase(&mut kept, ExecPhase::Reaping);
        let seen = read_exec_statuses(dir.path());
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].phase, ExecPhase::Reaping);
        assert_eq!(seen[0].last_output_unix_ms, Some(7));
        assert!(!serde_json::to_string(&seen[0]).unwrap().contains("make"));
        drop(kept);
        assert!(read_exec_statuses(dir.path()).is_empty());
    }
}
