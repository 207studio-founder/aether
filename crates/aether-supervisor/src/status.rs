use aether_exec::status::{ExecStatusRecord, STATUS_SUFFIX};
use std::path::Path;

pub const EXEC_STATUS_DIR_ENV: &str = "AETHER_EXEC_STATUS_DIR";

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

#[cfg(test)]
mod tests {
    use super::*;
    use aether_exec::status::{exec_cmd_key, mark_phase, ExecPhase, ExecStatusFile};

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
