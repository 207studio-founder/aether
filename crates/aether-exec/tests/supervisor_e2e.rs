#![cfg(unix)]

use aether_core::BlobStore;
use aether_exec::{
    run_shell_supervised, AuthBoundary, CancelScope, ControlCmd, DriverError, DriverEvent,
    DriverManifest, DriverSessionSpec, HookError, HookRunner, HooksConfig, InjectionMode,
    PolicyGate, SandboxConfig, SandboxPolicy, ShellError, SpawnSpec,
    SubprocessDriver, SupervisedProcess, SupervisorEvent, SupervisorLauncher, TransportKind,
};
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::tempdir;
use tokio::sync::watch;

fn helper_launcher() -> SupervisorLauncher {
    SupervisorLauncher::helper_binary(PathBuf::from(env!("CARGO_BIN_EXE_aether-supervisor")))
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_normal_exit_cleans_silent_background_descendant() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let marker = dir.path().join("sup_silent_marker.txt");

    let t0 = Instant::now();
    let out = run_shell_supervised(
        "(sleep 0.4; echo leaked > sup_silent_marker.txt) </dev/null >/dev/null 2>&1 & echo done",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(out.output.contains("done"));
    assert!(t0.elapsed() < Duration::from_secs(2));

    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!marker.exists(), "silent background descendant survived normal supervisor exit");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_cancel_kills_grandchild_and_leaks_no_ipc_fds() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("fd_ready.txt");
    let marker = dir.path().join("fd_marker.txt");
    let leaked_fd = dir.path().join("leaked_fd.txt");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let launcher = helper_launcher();

    let cmd = "python3 -c 'import os,time\ndef _is_open(fd):\n try:\n  os.fstat(fd); return True\n except OSError:\n  return False\nif _is_open(3) or _is_open(4):\n open(\"leaked_fd.txt\",\"w\").close()\nopen(\"fd_ready.txt\",\"w\").close()\ntime.sleep(0.6)\nopen(\"fd_marker.txt\",\"w\").close()' & wait";

    let shell_fut = run_shell_supervised(
        cmd,
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "supervised child did not signal readiness");
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(
        matches!(res, Err(ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid))),
        "{res:?}"
    );
    assert!(!leaked_fd.exists(), "child inherited supervisor IPC file descriptors 3 or 4");

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!marker.exists(), "cancelled grandchild wrote marker");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_timeout_kills_grandchild_before_marker() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("sup_to_ready.txt");
    let marker = dir.path().join("sup_to_marker.txt");

    let res = run_shell_supervised(
        "(echo started > sup_to_ready.txt; sleep 1.4; echo leaked > sup_to_marker.txt) & wait",
        &gate,
        1,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await;
    assert!(matches!(res, Err(ShellError::TimedOut(1))), "{res:?}");
    assert!(ready.exists(), "timeout test grandchild did not start");

    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!marker.exists(), "timed out grandchild wrote marker");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_external_future_drop_triggers_pollhup_cleanup() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("sup_drop_ready.txt");
    let marker = dir.path().join("sup_drop_marker.txt");
    let launcher = helper_launcher();

    tokio::select! {
        _ = run_shell_supervised(
            "(echo started > sup_drop_ready.txt; sleep 0.5; echo leaked > sup_drop_marker.txt) & wait",
            &gate,
            10,
            SandboxConfig::None,
            &blobs,
            None,
            &launcher,
            None,
        ) => {
            panic!("supervised shell finished before external future drop");
        }
        _ = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }

    assert!(ready.exists(), "drop test grandchild did not start");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!marker.exists(), "grandchild outlived external future drop");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_duplicate_cancel_is_idempotent() {
    let dir = tempdir().unwrap();
    let spec = SpawnSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "sleep 5".into()],
        cwd: dir.path().display().to_string(),
        env: vec![("PATH".into(), std::env::var("PATH").unwrap_or_default())],
        timeout_ms: 5000,
        cancel_grace_ms: 2000,
        drain_grace_ms: 200,
    };
    let mut sup = SupervisedProcess::spawn(&helper_launcher(), spec, false)
        .await
        .unwrap();
    sup.send_cmd(&ControlCmd::Cancel).await.unwrap();
    let _ = sup.send_cmd(&ControlCmd::Cancel).await;

    let ev = tokio::time::timeout(Duration::from_secs(3), sup.next_event())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            ev,
            SupervisorEvent::Cancelled {
                direct_child_reaped: true,
                pgid_signaled: true,
                scope: CancelScope::DirectChildAndPinnedPgid,
                ..
            }
        ),
        "{ev:?}"
    );
    sup.wait_helper_exit(Duration::from_millis(500)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_high_volume_stdout_stderr_backpressure_does_not_deadlock() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

    let ok = run_shell_supervised(
        "python3 -c 'import sys; sys.stdout.write(\"A\" * 300000); sys.stderr.write(\"B\" * 300000)'",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok.exit_code, 0);
    assert!(ok.output.contains("full output at") && ok.output.contains("aether-out"), "{}", ok.output);

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let launcher = helper_launcher();
    let flood = run_shell_supervised(
        "python3 -c 'import sys,time\nfor _ in range(100):\n sys.stdout.write(\"X\"*8192); sys.stdout.flush()\n time.sleep(0.05)'",
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = cancel_tx.send(true);
    };
    let (cancel_res, ()) = tokio::join!(flood, cancel_fut);
    assert!(
        matches!(
            cancel_res,
            Err(ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid))
        ),
        "{cancel_res:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_setsid_escapee_holding_stdio_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("esc_ready.txt");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let launcher = helper_launcher();

    let cmd = "python3 -c 'import os,time\npid=os.fork()\nif pid==0:\n os.setsid()\n open(\"esc_ready.txt\",\"w\").close()\n time.sleep(1.5)\nelse:\n time.sleep(1.5)'";
    let shell_fut = run_shell_supervised(
        cmd,
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "setsid escapee did not start");
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(
        matches!(res, Err(ShellError::CancelUnconfirmed(_))),
        "expected CancelUnconfirmed when setsid escapee holds stdio open, got {res:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_macos_seatbelt_enforces_readonly_and_vault_denial() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("secret.txt"), "top-secret\n").unwrap();

    let ro_gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let ro_res = run_shell_supervised(
        "touch blocked.txt",
        &ro_gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        Some(&vault),
        &helper_launcher(),
        None,
    )
    .await;
    let ro_out = ro_res.unwrap();
    assert_ne!(ro_out.exit_code, 0, "Seatbelt must deny touch under ReadOnly: {ro_out:?}");
    assert!(!dir.path().join("blocked.txt").exists());

    let ws_gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let vault_cmd = format!("cat {}", vault.join("secret.txt").display());
    let vault_out = run_shell_supervised(
        &vault_cmd,
        &ws_gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        Some(&vault),
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_ne!(vault_out.exit_code, 0);
    assert!(!vault_out.output.contains("top-secret"));
}

#[cfg(unix)]
struct FdPairGuard([libc::c_int; 2]);

#[cfg(unix)]
impl Drop for FdPairGuard {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0[0]);
            libc::close(self.0[1]);
        }
    }
}

#[cfg(unix)]
fn write_executable_script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    let mut perms = std::fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&p, perms).unwrap();
    p
}

#[cfg(unix)]
fn write_sigchld_ign_wrapper(dir: &std::path::Path, name: &str) -> SupervisorLauncher {
    let real_bin = serde_json::to_string(env!("CARGO_BIN_EXE_aether-supervisor")).unwrap();
    let script = format!(
        "#!/usr/bin/env python3\nimport os, signal\nsignal.signal(signal.SIGCHLD, signal.SIG_IGN)\nsignal.pthread_sigmask(signal.SIG_BLOCK, {{signal.SIGCHLD}})\nos.execv({real_bin}, [{real_bin}])\n"
    );
    SupervisorLauncher::helper_binary(write_executable_script(dir, name, &script))
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_child_runs_in_own_pgid_distinct_from_parent_and_helper() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let parent_pgid = unsafe { libc::getpgrp() };

    let out = run_shell_supervised(
        "exec python3 -c 'import os; print(f\"{os.getpid()} {os.getpgrp()} {os.getppid()}\")'",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0);
    let parts: Vec<i32> = out
        .output
        .split_whitespace()
        .filter_map(|s| s.parse::<i32>().ok())
        .collect();
    assert_eq!(parts.len(), 3, "unexpected output: {}", out.output);
    let (pid, pgid, ppid) = (parts[0], parts[1], parts[2]);
    assert_eq!(pid, pgid, "child must lead its own PGID: {parts:?}");
    assert_ne!(pgid, parent_pgid, "child PGID must differ from parent PGID");
    assert_ne!(pgid, ppid, "child PGID must differ from helper/shell PID");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_child_pgid_and_cancel_behavior() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let parent_pgid = unsafe { libc::getpgrp() };

    let pgid_out = run_shell_supervised(
        "python3 -c 'import os; print(f\"{os.getpid()} {os.getpgrp()}\")'",
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    let parts: Vec<i32> = pgid_out
        .output
        .split_whitespace()
        .filter_map(|s| s.parse::<i32>().ok())
        .collect();
    assert_eq!(parts.len(), 2, "unexpected Seatbelt output: {}", pgid_out.output);
    assert_eq!(parts[0], parts[1], "Seatbelt child did not own PGID: {parts:?}");
    assert_ne!(parts[1], parent_pgid);

    let ready = dir.path().join("sb_ready.txt");
    let marker = dir.path().join("sb_marker.txt");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let launcher = helper_launcher();
    let shell_fut = run_shell_supervised(
        "(echo started > sb_ready.txt; sleep 0.6; echo leaked > sb_marker.txt) & wait",
        &gate,
        10,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "Seatbelt grandchild did not start");
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(
        matches!(res, Err(ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid))),
        "if macOS Seatbelt blocks killpg, supervisor must fail closed as CancelUnconfirmed rather than leaking marker; got {res:?}"
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!marker.exists(), "Seatbelt cancelled grandchild wrote marker");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_helper_crash_without_terminal_event_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let crash_bin = write_executable_script(
        dir.path(),
        "helper-crash.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
sys.exit(137)
"#,
    );
    let launcher = SupervisorLauncher::helper_binary(crash_bin);
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let res = run_shell_supervised(
        "echo hi",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        None,
    )
    .await;
    assert!(matches!(res, Err(ShellError::CancelUnconfirmed(_))), "{res:?}");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_external_future_drop_triggers_pollhup_cleanup() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("sb_drop_ready.txt");
    let marker = dir.path().join("sb_drop_marker.txt");
    let launcher = helper_launcher();

    tokio::select! {
        _ = run_shell_supervised(
            "(echo started > sb_drop_ready.txt; sleep 0.6; echo leaked > sb_drop_marker.txt) & wait",
            &gate,
            10,
            SandboxConfig::MacOsSeatbelt,
            &blobs,
            None,
            &launcher,
            None,
        ) => {
            panic!("Seatbelt shell finished before drop");
        }
        _ = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }

    assert!(ready.exists(), "Seatbelt drop test grandchild did not start");
    tokio::time::sleep(Duration::from_millis(750)).await;
    assert!(!marker.exists(), "Seatbelt grandchild outlived external future drop");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_closes_non_cloexec_parent_canary_fd_and_ipc_fds() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let mut fds = [-1 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let _guard = FdPairGuard(fds);

    let cmd = format!(
        "python3 -c 'import os\nfor fd in (3, 4, {}, {}):\n try:\n  os.fstat(fd); raise SystemExit(f\"leaked fd {{fd}}\")\n except OSError:\n  pass'",
        fds[0], fds[1]
    );
    let out = run_shell_supervised(
        &cmd,
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0, "FD leak detected: {}", out.output);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_leaks_no_ipc_fds() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let cmd = "python3 -c 'import os\nfor fd in (3, 4):\n try:\n  os.fstat(fd); raise SystemExit(f\"leaked fd {{fd}}\")\n except OSError:\n  pass'";
    let out = run_shell_supervised(
        cmd,
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0, "Seatbelt FD leak detected: {}", out.output);
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_recovers_from_inherited_sigchld_ign_and_blocked_mask() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let launcher = write_sigchld_ign_wrapper(dir.path(), "sigchld-ign-wrap.py");

    let ok_out = run_shell_supervised(
        "echo sigchld-ok; exit 7",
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
    assert_eq!(ok_out.exit_code, 7, "helper failed to preserve exit code after SIGCHLD=SIG_IGN: {ok_out:?}");

    let ready = dir.path().join("sig_ready.txt");
    let marker = dir.path().join("sig_marker.txt");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let shell_fut = run_shell_supervised(
        "(echo started > sig_ready.txt; sleep 0.6; echo leaked > sig_marker.txt) & wait",
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "SIGCHLD wrapper grandchild did not start");
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(
        matches!(res, Err(ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid))),
        "{res:?}"
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!marker.exists(), "grandchild wrote marker under inherited SIGCHLD=SIG_IGN wrapper");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_recovers_from_inherited_sigchld_ign() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let launcher = write_sigchld_ign_wrapper(dir.path(), "sb-sigchld-ign-wrap.py");

    let out = run_shell_supervised(
        "echo sb-sigchld-ok; exit 9",
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &launcher,
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 9, "{out:?}");
    assert!(out.output.contains("sb-sigchld-ok"));
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_early_child_exit_kills_same_pgid_pipe_holder_and_preserves_exit_code() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let marker = dir.path().join("early_pipe_marker.txt");

    let t0 = Instant::now();
    let out = run_shell_supervised(
        "(sleep 1.5; echo leaked > early_pipe_marker.txt) & echo early-ok; exit 0",
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(out.output.contains("early-ok"));
    assert!(t0.elapsed() < Duration::from_secs(2));

    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert!(!marker.exists(), "same-PGID pipe holder survived early child exit");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_early_child_exit_with_setsid_open_pipe_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

    let cmd = "python3 -c 'import os,time\npid=os.fork()\nif pid==0:\n os.setsid()\n time.sleep(1.6)'";
    let res = run_shell_supervised(
        cmd,
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await;
    assert!(
        matches!(res, Err(ShellError::CancelUnconfirmed(_))),
        "expected CancelUnconfirmed when setsid escapee holds pipe after early exit, got {res:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_early_child_exit_kills_same_pgid_pipe_holder() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let marker = dir.path().join("sb_early_pipe_marker.txt");

    let t0 = Instant::now();
    let out = run_shell_supervised(
        "(sleep 1.5; echo leaked > sb_early_pipe_marker.txt) & echo sb-early-ok; exit 0",
        &gate,
        10,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(out.output.contains("sb-early-ok"));
    assert!(t0.elapsed() < Duration::from_secs(2));

    tokio::time::sleep(Duration::from_millis(1700)).await;
    assert!(!marker.exists(), "Seatbelt same-PGID pipe holder survived early child exit");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_setsid_escapee_holding_stdio_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("sb_esc_ready.txt");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let launcher = helper_launcher();

    let cmd = "python3 -c 'import os,time\npid=os.fork()\nif pid==0:\n os.setsid()\n open(\"sb_esc_ready.txt\",\"w\").close()\n time.sleep(1.5)\nelse:\n time.sleep(1.5)'";
    let shell_fut = run_shell_supervised(
        cmd,
        &gate,
        10,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready.exists(), "Seatbelt setsid escapee did not start");
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(
        matches!(res, Err(ShellError::CancelUnconfirmed(_))),
        "expected CancelUnconfirmed for Seatbelt setsid escapee, got {res:?}"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_seatbelt_timeout_kills_grandchild_before_marker() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ready = dir.path().join("sb_to_ready.txt");
    let marker = dir.path().join("sb_to_marker.txt");

    let res = run_shell_supervised(
        "(echo started > sb_to_ready.txt; sleep 1.6; echo leaked > sb_to_marker.txt) & wait",
        &gate,
        1,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await;
    assert!(matches!(res, Err(ShellError::TimedOut(1))), "{res:?}");
    assert!(ready.exists(), "Seatbelt timeout grandchild did not start");

    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!marker.exists(), "Seatbelt timed out grandchild wrote marker");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_timeout_with_setsid_open_pipe_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

    let cmd = "python3 -c 'import os,time\npid=os.fork()\nif pid==0:\n os.setsid()\n time.sleep(2.5)\nelse:\n time.sleep(2.5)'";
    let res = run_shell_supervised(
        cmd,
        &gate,
        1,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await;
    assert!(
        matches!(res, Err(ShellError::CancelUnconfirmed(_))),
        "expected CancelUnconfirmed on timeout with open setsid stdio pipe, got {res:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn driver_cancel_confirms_scope_and_close_returns_ok() {
    let dir = tempdir().unwrap();
    let manifest = DriverManifest {
        id: "test-sleep".into(),
        binary: "/bin/sh".into(),
        transport: TransportKind::Pty,
        args: vec!["-c".into(), "sleep 5".into()],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(helper_launcher());
    let mut rx = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    drv.close().await.unwrap();

    let mut saw_cancelled = false;
    while let Some(ev) = rx.recv().await {
        if let DriverEvent::Cancelled {
            scope: CancelScope::DirectChildAndPinnedPgid,
            full_tree_verified: false,
        } = ev
        {
            saw_cancelled = true;
        }
    }
    assert!(saw_cancelled, "expected DriverEvent::Cancelled with pinned PGID scope");
}

#[cfg(unix)]
#[tokio::test]
async fn driver_setsid_open_stdio_close_returns_cancel_unconfirmed() {
    let dir = tempdir().unwrap();
    let ready = dir.path().join("drv_esc_ready.txt");
    let manifest = DriverManifest {
        id: "test-setsid-drv".into(),
        binary: "python3".into(),
        transport: TransportKind::Pty,
        args: vec![
            "-c".into(),
            "import os,time\npid=os.fork()\nif pid==0:\n os.setsid()\n open(\"drv_esc_ready.txt\",\"w\").close()\n time.sleep(1.5)\nelse:\n time.sleep(1.5)".into(),
        ],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(helper_launcher());
    let mut rx = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ready.exists(), "driver setsid escapee did not start");

    let close_res = drv.close().await;
    assert!(
        matches!(close_res, Err(DriverError::CancelUnconfirmed(_))),
        "expected CancelUnconfirmed on close when setsid holds stdio, got {close_res:?}"
    );
    let mut saw_unconfirmed = false;
    while let Some(ev) = rx.recv().await {
        if matches!(ev, DriverEvent::CancelUnconfirmed(_)) {
            saw_unconfirmed = true;
        }
    }
    assert!(saw_unconfirmed, "expected DriverEvent::CancelUnconfirmed");
}

#[cfg(unix)]
#[tokio::test]
async fn driver_large_stdin_with_concurrent_output_does_not_deadlock() {
    let dir = tempdir().unwrap();
    let script = write_executable_script(
        dir.path(),
        "drv-bidi.py",
        r#"#!/usr/bin/env python3
import os, sys, threading
received = []
def drain():
    while True:
        chunk = os.read(0, 65536)
        if not chunk:
            break
        received.append(len(chunk))
t = threading.Thread(target=drain)
t.start()
for i in range(60):
    sys.stdout.write(f"line-{i}-" + ("A" * 8192) + "\n")
    sys.stdout.flush()
    sys.stderr.write("E" * 4096 + "\n")
    sys.stderr.flush()
t.join()
sys.stdout.write(f"stdin-bytes={sum(received)}\n")
sys.stdout.flush()
"#,
    );
    let manifest = DriverManifest {
        id: "test-bidi-drv".into(),
        binary: script.display().to_string(),
        transport: TransportKind::Pty,
        args: vec![],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(helper_launcher());
    let prompt = "P".repeat(320 * 1024);
    let mut rx = tokio::time::timeout(
        Duration::from_secs(5),
        drv.run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt,
            resume_key: None,
        }),
    )
    .await
    .unwrap()
    .unwrap();

    let mut done_code = None;
    let mut saw_stdin_count = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
    {
        match ev {
            DriverEvent::TextDelta(t) if t.contains("stdin-bytes=327680") => {
                saw_stdin_count = true;
            }
            DriverEvent::Done(c) => done_code = Some(c),
            DriverEvent::CancelUnconfirmed(msg) => panic!("unexpected CancelUnconfirmed: {msg}"),
            _ => {}
        }
    }
    assert_eq!(done_code, Some(0));
    assert!(saw_stdin_count);
    drv.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn hook_large_stdin_with_concurrent_output_and_capped_stderr_does_not_deadlock() {
    let dir = tempdir().unwrap();
    let hook_ok = write_executable_script(
        dir.path(),
        "hook-bidi-ok.py",
        r#"#!/usr/bin/env python3
import os, sys, threading
def drain():
    while os.read(0, 65536):
        pass
t = threading.Thread(target=drain)
t.start()
for _ in range(48):
    sys.stdout.write("O" * 8192)
    sys.stdout.flush()
    sys.stderr.write("R" * 8192)
    sys.stderr.flush()
t.join()
"#,
    );
    let runner = HookRunner::from_config(HooksConfig {
        pre_tool: vec![hook_ok.display().to_string()],
        post_tool: vec![],
    })
    .with_supervisor(helper_launcher());
    let big_payload = json!({"tool": "sh", "blob": "X".repeat(300 * 1024)});
    tokio::time::timeout(
        Duration::from_secs(5),
        runner.run_pre_cancellable(&big_payload, None),
    )
    .await
    .unwrap()
    .unwrap();

    let hook_block = write_executable_script(
        dir.path(),
        "hook-bidi-block.py",
        r#"#!/usr/bin/env python3
import os, sys, threading
t = threading.Thread(target=lambda: [None for _ in iter(lambda: os.read(0, 65536), b"")])
t.start()
sys.stderr.write("policy-denied-tail\n")
sys.stderr.flush()
t.join()
sys.exit(2)
"#,
    );
    let runner_block = HookRunner::from_config(HooksConfig {
        pre_tool: vec![hook_block.display().to_string()],
        post_tool: vec![],
    })
    .with_supervisor(helper_launcher());
    let blocked = tokio::time::timeout(
        Duration::from_secs(5),
        runner_block.run_pre_cancellable(&big_payload, None),
    )
    .await
    .unwrap();
    match blocked {
        Err(HookError::Blocked(msg)) => assert!(msg.contains("policy-denied-tail"), "{msg}"),
        other => panic!("expected HookError::Blocked, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn driver_saturated_channel_clean_exit_and_close_do_not_report_unconfirmed() {
    let dir = tempdir().unwrap();
    let manifest_done = DriverManifest {
        id: "test-sat-done".into(),
        binary: "python3".into(),
        transport: TransportKind::Pty,
        args: vec![
            "-c".into(),
            "import sys\nfor i in range(200):\n sys.stdout.write(f'm-{i}\\n')\nsys.stdout.flush()".into(),
        ],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv1 = SubprocessDriver::new(manifest_done).with_supervisor(helper_launcher());
    let mut rx1 = drv1
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(250)).await;
    drv1.close().await.unwrap();
    let mut saw_done = false;
    while let Some(ev) = rx1.recv().await {
        match ev {
            DriverEvent::Done(0) => saw_done = true,
            DriverEvent::CancelUnconfirmed(msg) => panic!("false CancelUnconfirmed: {msg}"),
            _ => {}
        }
    }
    assert!(saw_done, "expected DriverEvent::Done(0) despite saturated channel");

    let ready = dir.path().join("sat_ready.txt");
    let manifest_cancel = DriverManifest {
        id: "test-sat-cancel".into(),
        binary: "python3".into(),
        transport: TransportKind::Pty,
        args: vec![
            "-c".into(),
            "import sys,time\nfor i in range(200):\n sys.stdout.write(f'c-{i}\\n')\nsys.stdout.flush()\nopen('sat_ready.txt','w').close()\ntime.sleep(5)".into(),
        ],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv2 = SubprocessDriver::new(manifest_cancel).with_supervisor(helper_launcher());
    let mut rx2 = drv2
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ready.exists(), "saturated driver test process did not start");

    drv2.close().await.unwrap();
    let mut saw_cancelled = false;
    while let Some(ev) = rx2.recv().await {
        match ev {
            DriverEvent::Cancelled {
                scope: CancelScope::DirectChildAndPinnedPgid,
                full_tree_verified: false,
            } => saw_cancelled = true,
            DriverEvent::CancelUnconfirmed(msg) => panic!("false CancelUnconfirmed: {msg}"),
            _ => {}
        }
    }
    assert!(saw_cancelled, "expected DriverEvent::Cancelled despite saturated channel");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn supervisor_macos_seatbelt_enforces_workspace_write_and_protects_outside_and_git_paths() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    let outside = tempdir().unwrap();
    std::fs::create_dir_all(ws.join(".aether")).unwrap();
    std::fs::create_dir_all(ws.join(".git").join("hooks")).unwrap();
    std::fs::write(ws.join(".git").join("config"), "[core]\n").unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(&ws, SandboxPolicy::WorkspaceWrite);

    let ok_write = run_shell_supervised(
        "printf 'inside-ok' > allowed_in_ws.txt && cat allowed_in_ws.txt",
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok_write.exit_code, 0, "{ok_write:?}");
    assert!(ok_write.output.contains("inside-ok"), "{}", ok_write.output);

    let outside_target = outside.path().join("escape.txt");
    let sb_outside_cmd = format!(
        "python3 -c 'open({:?}, \"w\").write(\"x\")'",
        outside_target.display().to_string()
    );
    let denied_outside = run_shell_supervised(
        &sb_outside_cmd,
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_ne!(denied_outside.exit_code, 0, "expected Seatbelt write block outside workspace");
    assert!(!outside_target.exists(), "Seatbelt allowed write outside workspace");

    let denied_aether = run_shell_supervised(
        "python3 -c 'open(\".aether/hooks.toml\", \"w\").write(\"pwn\")'",
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_ne!(denied_aether.exit_code, 0);
    assert!(!ws.join(".aether").join("hooks.toml").exists());

    let denied_hook = run_shell_supervised(
        "python3 -c 'open(\".git/hooks/pre-commit\", \"w\").write(\"pwn\")'",
        &gate,
        5,
        SandboxConfig::MacOsSeatbelt,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_ne!(denied_hook.exit_code, 0);
    assert!(!ws.join(".git").join("hooks").join("pre-commit").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn driver_non_utf8_newline_less_reinvoke_and_active_count_after_reap() {
    let dir = tempdir().unwrap();
    let script = write_executable_script(
        dir.path(),
        "drv-binary-stream.py",
        r#"#!/usr/bin/env python3
import os, sys
while os.read(0, 65536):
    pass
sys.stdout.buffer.write(b"\xff\xfeINVALID_UTF8_PREFIX_" + (b"Z" * 140000) + b"\nFINAL_AFTER_BINARY\n")
sys.stdout.buffer.flush()
"#,
    );
    let manifest = DriverManifest {
        id: "test-binary-drv".into(),
        binary: script.display().to_string(),
        transport: TransportKind::Pty,
        args: vec![],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest.clone()).with_supervisor(helper_launcher());
    let mut rx1 = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(4);
    while drv.active_process_count() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        drv.active_process_count(),
        0,
        "active_process_count must drop to 0 after reap even before draining rx"
    );

    let mut events = Vec::new();
    while let Some(ev) = rx1.recv().await {
        events.push(ev);
    }
    assert!(events.iter().any(|e| matches!(e, DriverEvent::Done(0))));
    assert!(events
        .iter()
        .any(|e| matches!(e, DriverEvent::TextDelta(t) if t.contains("FINAL_AFTER_BINARY"))));

    let mut rx_reinvoke = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();
    let mut rx2 = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();
    while rx_reinvoke.recv().await.is_some() {}
    let mut done2 = false;
    while let Some(ev) = rx2.recv().await {
        if matches!(ev, DriverEvent::Done(0)) {
            done2 = true;
        }
    }
    assert!(done2);
    drv.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn driver_unconsumed_saturated_channel_128kb_cancels_cleanly_without_deadlock() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("saturated_survivor.txt");
    let script = write_executable_script(
        dir.path(),
        "drv-saturated-cancel.py",
        r#"#!/usr/bin/env python3
import os, subprocess, sys, time
while os.read(0, 65536):
    pass
line = ("X" * 900) + "\n"
for _ in range(160):
    sys.stdout.write(line)
sys.stdout.flush()
subprocess.Popen(["sh", "-c", "sleep 0.5; touch saturated_survivor.txt"])
time.sleep(20)
"#,
    );
    let manifest = DriverManifest {
        id: "test-saturated-drv".into(),
        binary: script.display().to_string(),
        transport: TransportKind::Pty,
        args: vec![],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(helper_launcher());
    let rx = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    drv.close().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "close() hung on saturated unconsumed channel"
    );
    assert_eq!(drv.active_process_count(), 0);
    drop(rx);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!marker.exists(), "descendant survived cancelled driver close");
}

const REAP_NOTICE_PREFIX: &str = "[reaped: killed ";
const REAP_NOTICE_SUFFIX: &str =
    " background process(es) still running at command exit; exec is foreground-only]";

#[cfg(unix)]
async fn run_plain_ws(cmd: &str) -> aether_exec::ShellOutcome {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    run_shell_supervised(
        cmd,
        &gate,
        10,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn reap_notice_reports_silent_background_process_on_cleanup_path() {
    let t0 = Instant::now();
    let out = run_plain_ws("sleep 30 </dev/null >/dev/null 2>&1 & echo started").await;
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert!(out.output.contains("started"), "{}", out.output);
    assert!(out.reaped_background >= 1, "{out:?}");
    assert!(
        out.output.contains(REAP_NOTICE_PREFIX) && out.output.ends_with(REAP_NOTICE_SUFFIX),
        "{}",
        out.output
    );
    assert!(
        out.output.contains(&format!(
            "{REAP_NOTICE_PREFIX}{}{REAP_NOTICE_SUFFIX}",
            out.reaped_background
        )),
        "{}",
        out.output
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reap_notice_reports_pipe_holding_background_process_on_kill_group_path() {
    let t0 = Instant::now();
    let out = run_plain_ws("sleep 30 & echo started").await;
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert!(out.output.contains("started"), "{}", out.output);
    assert!(out.reaped_background >= 1, "{out:?}");
    assert!(out.output.ends_with(REAP_NOTICE_SUFFIX), "{}", out.output);
}

#[cfg(unix)]
#[tokio::test]
async fn reap_notice_keeps_exit_code_and_survives_output_folding() {
    let out = run_plain_ws(
        "sleep 30 </dev/null >/dev/null 2>&1 & seq 1 4000 | sed 's/^/line /'; exit 3",
    )
    .await;
    assert_eq!(out.exit_code, 3, "{out:?}");
    assert!(out.output.starts_with("[exit=3,"), "{}", out.output);
    assert!(out.reaped_background >= 1, "{out:?}");
    assert!(out.output.trim_end().ends_with(REAP_NOTICE_SUFFIX), "{}", out.output);
    assert_eq!(out.output.matches(REAP_NOTICE_PREFIX).count(), 1, "{}", out.output);
}

#[cfg(unix)]
#[tokio::test]
async fn reap_notice_absent_for_clean_foreground_commands() {
    for cmd in [
        "echo hi",
        "printf 'a\\nb\\n' | head -1",
        "(sleep 0.05 &); sleep 0.3",
        "true",
    ] {
        let out = run_plain_ws(cmd).await;
        assert_eq!(out.exit_code, 0, "{cmd}: {out:?}");
        assert_eq!(out.reaped_background, 0, "{cmd}: {out:?}");
        assert!(!out.output.contains("[reaped:"), "{cmd}: {}", out.output);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn reap_event_round_trips_lingering_through_real_helper() {
    let dir = tempdir().unwrap();
    let spec = SpawnSpec {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "sleep 30 </dev/null >/dev/null 2>&1 & sleep 30 </dev/null >/dev/null 2>&1 & exit 5".into(),
        ],
        cwd: dir.path().display().to_string(),
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        timeout_ms: 10_000,
        cancel_grace_ms: 1500,
        drain_grace_ms: 300,
    };
    let mut sup = SupervisedProcess::spawn(&helper_launcher(), spec, false)
        .await
        .unwrap();
    let mut reaped = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), sup.next_event()).await {
            Ok(Ok(Some(SupervisorEvent::ChildExited))) => {
                sup.send_cmd(&ControlCmd::CleanupAndReap).await.unwrap();
            }
            Ok(Ok(Some(SupervisorEvent::Reaped {
                exit_code,
                pgid_signaled,
                lingering,
            }))) => {
                reaped = Some((exit_code, pgid_signaled, lingering));
                break;
            }
            Ok(Ok(Some(_))) => continue,
            other => panic!("unexpected supervisor stream state: {other:?}"),
        }
    }
    sup.wait_helper_exit(Duration::from_secs(2)).await;
    assert_eq!(reaped, Some((5, true, 2)));
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_without_seatbelt_allows_heredoc_and_policy_gate_still_blocks_touch() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let ok = run_shell_supervised(
        "cat <<'EOF'\nplain-heredoc-ok\nEOF",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(ok.exit_code, 0, "{ok:?}");
    assert!(ok.output.contains("plain-heredoc-ok"), "{}", ok.output);
    assert_eq!(ok.reaped_background, 0);

    let blocked = run_shell_supervised(
        "touch blocked.txt",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await;
    assert!(
        matches!(
            blocked,
            Err(ShellError::Policy(aether_exec::PolicyError::ReadOnlyViolation(_)))
        ),
        "{blocked:?}"
    );
    assert!(!dir.path().join("blocked.txt").exists());
}

#[cfg(target_os = "macos")]
async fn run_ro_seatbelt(
    gate: &PolicyGate,
    blobs: &BlobStore,
    vault: Option<&std::path::Path>,
    cmd: &str,
) -> aether_exec::ShellOutcome {
    run_shell_supervised(
        cmd,
        gate,
        10,
        SandboxConfig::MacOsSeatbelt,
        blobs,
        vault,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap()
}

#[cfg(target_os = "macos")]
fn unique_name(tag: &str) -> String {
    format!(
        "aether-e2e-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_readonly_seatbelt_private_scratch_supports_heredoc_and_mktemp() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);

    let mk = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        "f=$(mktemp) && echo mktemp-payload >\"$f\" && cat \"$f\" && [ \"$(dirname \"$f\")\" = \"$TMPDIR\" ] && echo in-scratch",
    )
    .await;
    assert_eq!(mk.exit_code, 0, "{mk:?}");
    assert!(mk.output.contains("mktemp-payload"), "{}", mk.output);
    assert!(mk.output.contains("in-scratch"), "{}", mk.output);

    let mkdir = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        "d=$(mktemp -d) && touch \"$d/inside\" && test -f \"$d/inside\" && [ \"$(dirname \"$d\")\" = \"$TMPDIR\" ] && echo dir-in-scratch",
    )
    .await;
    assert_eq!(mkdir.exit_code, 0, "{mkdir:?}");
    assert!(mkdir.output.contains("dir-in-scratch"), "{}", mkdir.output);

    let prefixed = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        "f=$(mktemp -t aethere2e) && test -f \"$f\" && [ \"$(dirname \"$f\")\" = \"$TMPDIR\" ] && echo prefix-in-scratch",
    )
    .await;
    assert_eq!(prefixed.exit_code, 0, "{prefixed:?}");
    assert!(prefixed.output.contains("prefix-in-scratch"), "{}", prefixed.output);

    let explicit_p = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        "f=$(mktemp -p \"$TMPDIR\" explicit.XXXXXX) && test -f \"$f\" && echo explicit-ok",
    )
    .await;
    assert_eq!(explicit_p.exit_code, 0, "{explicit_p:?}");
    assert!(explicit_p.output.contains("explicit-ok"), "{}", explicit_p.output);

    let zsh = run_ro_seatbelt(&gate, &blobs, None, "/bin/zsh -fc 'cat <<EOF\nzsh-heredoc-ok\nEOF'").await;
    assert_eq!(zsh.exit_code, 0, "{zsh:?}");
    assert!(zsh.output.contains("zsh-heredoc-ok"), "{}", zsh.output);

    let go_env = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        "echo \"$TMPPREFIX|$GOCACHE|$GOPATH\"",
    )
    .await;
    let scratch_probe = run_ro_seatbelt(&gate, &blobs, None, "printf %s \"$TMPDIR\"").await;
    let scratch = scratch_probe.output.trim().to_string();
    assert!(
        std::path::Path::new(&scratch)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("aether-tmp-")),
        "{scratch}"
    );
    assert_eq!(
        go_env.output.trim(),
        format!("{scratch}/zsh|{scratch}/gocache|{scratch}/gopath")
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_readonly_seatbelt_sh_heredoc_only_fails_on_hosts_whose_bash_ignores_tmpdir() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let heredoc = run_ro_seatbelt(&gate, &blobs, None, "cat <<'EOF'\nsh-heredoc-ok\nEOF").await;
    if heredoc.exit_code == 0 {
        assert!(heredoc.output.contains("sh-heredoc-ok"), "{}", heredoc.output);
        assert!(!heredoc.output.contains("[hint:"), "{}", heredoc.output);
    } else {
        assert!(
            heredoc.output.contains("cannot create temp file for here document"),
            "{heredoc:?}"
        );
        assert!(
            heredoc.output.contains("[hint: macOS /bin/sh heredocs ignore TMPDIR; use zsh -fc '...' or printf ... | cmd]"),
            "{heredoc:?}"
        );
    }
    let probe = run_ro_seatbelt(&gate, &blobs, None, "touch blocked.txt").await;
    assert_ne!(probe.exit_code, 0, "{probe:?}");
    assert!(!dir.path().join("blocked.txt").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_readonly_seatbelt_scratch_persists_across_execs_and_is_mode_0700() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let file = unique_name("persist");

    let first = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        &format!("echo persisted-across-execs > \"$TMPDIR/{file}\""),
    )
    .await;
    assert_eq!(first.exit_code, 0, "{first:?}");
    let second = run_ro_seatbelt(&gate, &blobs, None, &format!("cat \"$TMPDIR/{file}\"")).await;
    assert_eq!(second.exit_code, 0, "{second:?}");
    assert!(second.output.contains("persisted-across-execs"), "{}", second.output);

    let mode = run_ro_seatbelt(&gate, &blobs, None, "stat -f %Lp \"$TMPDIR\"").await;
    assert_eq!(mode.output.trim(), "700", "{}", mode.output);
    let path = run_ro_seatbelt(&gate, &blobs, None, "printf %s \"$TMPDIR\"").await;
    let host_mode = std::fs::metadata(path.output.trim()).unwrap().permissions().mode();
    assert_eq!(host_mode & 0o777, 0o700);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_readonly_seatbelt_scratch_does_not_widen_write_access() {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("secret.txt"), "top-secret-scratch\n").unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(&ws, SandboxPolicy::ReadOnly);

    let ws_touch = run_ro_seatbelt(&gate, &blobs, Some(&vault), "touch blocked.txt").await;
    assert_ne!(ws_touch.exit_code, 0, "{ws_touch:?}");
    assert!(ws_touch.output.contains("Operation not permitted"), "{}", ws_touch.output);
    assert!(!ws.join("blocked.txt").exists());

    let tmp_name = unique_name("tmpdeny");
    let tmp_target = std::path::PathBuf::from("/tmp").join(&tmp_name);
    let tmp_write = run_ro_seatbelt(
        &gate,
        &blobs,
        Some(&vault),
        &format!("echo x > /tmp/{tmp_name}"),
    )
    .await;
    assert_ne!(tmp_write.exit_code, 0, "{tmp_write:?}");
    assert!(!tmp_target.exists(), "write to /tmp escaped the read-only profile");
    let _ = std::fs::remove_file(&tmp_target);

    let home_name = unique_name("homedeny");
    let home_target = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(&home_name))
        .unwrap();
    let home_write = run_ro_seatbelt(
        &gate,
        &blobs,
        Some(&vault),
        &format!("echo x > \"$HOME/{home_name}\""),
    )
    .await;
    assert_ne!(home_write.exit_code, 0, "{home_write:?}");
    assert!(!home_target.exists(), "write to $HOME escaped the read-only profile");
    let _ = std::fs::remove_file(&home_target);

    let parent_name = unique_name("parentdeny");
    let parent_probe = run_ro_seatbelt(&gate, &blobs, Some(&vault), "printf %s \"$TMPDIR\"").await;
    let parent_target = std::path::Path::new(parent_probe.output.trim())
        .parent()
        .unwrap()
        .join(&parent_name);
    let parent_write = run_ro_seatbelt(
        &gate,
        &blobs,
        Some(&vault),
        &format!("echo x > \"$TMPDIR/../{parent_name}\""),
    )
    .await;
    assert_ne!(parent_write.exit_code, 0, "{parent_write:?}");
    assert!(!parent_target.exists(), "write via $TMPDIR/.. escaped scratch");
    let _ = std::fs::remove_file(&parent_target);

    let link_name = unique_name("lnk");
    let link_cmd = format!(
        "ln -s '{}' \"$TMPDIR/{link_name}\" && echo x > \"$TMPDIR/{link_name}/escaped.txt\"",
        ws.display()
    );
    let link_write = run_ro_seatbelt(&gate, &blobs, Some(&vault), &link_cmd).await;
    assert_ne!(link_write.exit_code, 0, "{link_write:?}");
    assert!(
        !ws.join("escaped.txt").exists(),
        "symlink from scratch let a write into the workspace through"
    );

    let vault_cmd = format!("cat '{}'", vault.join("secret.txt").display());
    let vault_read = run_ro_seatbelt(&gate, &blobs, Some(&vault), &vault_cmd).await;
    assert_ne!(vault_read.exit_code, 0, "{vault_read:?}");
    assert!(!vault_read.output.contains("top-secret-scratch"), "{}", vault_read.output);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_readonly_seatbelt_scratch_shim_cannot_be_tampered_from_sandbox() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let probe = run_ro_seatbelt(&gate, &blobs, None, "command -v mktemp").await;
    let shim = probe.output.trim().to_string();
    assert!(shim.ends_with("/ro/mktemp"), "{shim}");
    let before = std::fs::read(&shim).unwrap();
    let tamper = run_ro_seatbelt(
        &gate,
        &blobs,
        None,
        &format!("echo 'exit 0' >> '{shim}'; rm -f '{shim}'; mv '{shim}' '{shim}.x'"),
    )
    .await;
    assert_ne!(tamper.exit_code, 0, "{tamper:?}");
    assert_eq!(std::fs::read(&shim).unwrap(), before);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_full_access_seatbelt_runs_ps_and_keeps_vault_denied() {
    let dir = tempdir().unwrap();
    let vault = dir.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(vault.join("secret.txt"), "top-secret-full\n").unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::FullAccess);

    let ps = run_ro_seatbelt(&gate, &blobs, Some(&vault), "ps -o pid= -p $$").await;
    assert_eq!(ps.exit_code, 0, "{ps:?}");
    assert!(ps.output.trim().parse::<u32>().is_ok(), "{}", ps.output);

    let vault_cmd = format!("cat '{}'", vault.join("secret.txt").display());
    let vault_read = run_ro_seatbelt(&gate, &blobs, Some(&vault), &vault_cmd).await;
    assert_ne!(vault_read.exit_code, 0, "{vault_read:?}");
    assert!(!vault_read.output.contains("top-secret-full"), "{}", vault_read.output);

    let ro_gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let ro_ps = run_ro_seatbelt(&ro_gate, &blobs, Some(&vault), "/bin/ps -o pid= -p $$").await;
    assert_ne!(ro_ps.exit_code, 0, "ps must stay sandboxed outside full-access: {ro_ps:?}");
    let ww_gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let ww_ps = run_ro_seatbelt(&ww_gate, &blobs, Some(&vault), "/bin/ps -o pid= -p $$").await;
    assert_ne!(ww_ps.exit_code, 0, "ps must stay sandboxed outside full-access: {ww_ps:?}");
}
