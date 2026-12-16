use aether_core::BlobStore;
use aether_exec::{
    run_shell_supervised, PolicyGate, SandboxConfig, SandboxPolicy, ShellError, SupervisorLauncher,
    SUPERVISOR_SUBCOMMAND,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::tempdir;
use tokio::sync::watch;

fn pid_alive(pid: i32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[tokio::test]
async fn aether_self_subcommand_supervise_exec_runs_and_reaps_grandchild_on_cancel() {
    let aether_bin = PathBuf::from(env!("CARGO_BIN_EXE_aether"));
    let launcher = SupervisorLauncher::SelfSubcommand {
        exe: aether_bin,
        subcommand: SUPERVISOR_SUBCOMMAND.to_string(),
    };

    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(&ws, SandboxPolicy::WorkspaceWrite);

    let ok = run_shell_supervised(
        "printf 'sup_ok\n'",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok.exit_code, 0);
    assert!(ok.output.contains("sup_ok"));

    let pid_file = ws.join("grandchild.pid");
    let cmd = format!(
        "sleep 30 & echo $! > \"{}\"; wait",
        pid_file.display()
    );
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let pid_file_wait = pid_file.clone();
    tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(raw) = std::fs::read_to_string(&pid_file_wait) {
                if !raw.trim().is_empty() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = cancel_tx.send(true);
    });

    let err = run_shell_supervised(
        &cmd,
        &gate,
        30,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, ShellError::Cancelled(_)),
        "expected clean cancellation, got: {err:?}"
    );

    let gpid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let reap_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < reap_deadline && pid_alive(gpid) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pid_alive(gpid),
        "grandchild pid {gpid} survived __supervise-exec cancellation"
    );
}
