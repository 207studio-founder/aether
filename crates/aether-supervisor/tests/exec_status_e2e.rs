#![cfg(unix)]

use aether_core::BlobStore;
use aether_exec::{
    exec_cmd_key, run_shell_supervised_tracked, ExecPhase, PolicyGate,
    SandboxConfig, SandboxPolicy, SupervisorLauncher,
};
use aether_supervisor::read_exec_statuses;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[tokio::test]
async fn tracked_exec_publishes_running_phase_and_output_age_then_cleans_up() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    let status_dir = dir.path().join("status");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&status_dir).unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(&ws, SandboxPolicy::WorkspaceWrite);
    let launcher =
        SupervisorLauncher::helper_binary(PathBuf::from(env!("CARGO_BIN_EXE_aether-supervisor")));
    let cmd = "printf started; sleep 2; printf done";

    let run = run_shell_supervised_tracked(
        cmd,
        &gate,
        None,
        Some(10),
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        None,
        Some(&status_dir),
    );
    let poll = async {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let seen = read_exec_statuses(&status_dir);
            if let Some(rec) = seen.iter().find(|r| r.last_output_unix_ms.is_some()) {
                return Some(rec.clone());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    };
    let (out, seen) = tokio::join!(run, poll);
    let out = out.unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert!(out.output.contains("started") && out.output.contains("done"), "{}", out.output);
    let rec = seen.expect("status record with last output must appear while the command runs");
    assert_eq!(rec.phase, ExecPhase::Running);
    assert_eq!(rec.cmd_key, exec_cmd_key(cmd));
    assert!(rec.last_output_unix_ms.unwrap() >= rec.started_unix_ms, "{rec:?}");
    assert!(read_exec_statuses(&status_dir).is_empty(), "status record must be removed after exec returns");
    assert_eq!(std::fs::read_dir(&status_dir).unwrap().count(), 0);
}
