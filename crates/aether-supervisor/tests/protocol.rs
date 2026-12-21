use aether_core::BlobStore;
use aether_exec::{
    run_shell_supervised, AuthBoundary, CancelScope, ControlCmd, DriverError, DriverManifest,
    DriverSessionSpec, InjectionMode, LineFramer, PolicyGate, SandboxConfig, SandboxPolicy,
    ShellError, SpawnSpec, SubprocessDriver, SupervisorEvent, SupervisorLauncher, TransportKind,
    SUPERVISOR_SUBCOMMAND,
};
#[cfg(unix)]
use aether_exec::{DriverEvent, HookError, HookRunner, HooksConfig};
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::time::Duration;
use tempfile::tempdir;
#[cfg(unix)]
use tokio::sync::watch;

#[test]
fn line_framer_handles_partial_bytes_splits_and_rejects_oversize() {
    let mut framer = LineFramer::new(32);
    let mut all = Vec::new();
    for b in b"{\"cmd\":\"ping\"}\n\r\n{\"cmd\":\"pong\"}\n" {
        all.extend(framer.push(&[*b]).unwrap());
    }
    assert_eq!(all, vec!["{\"cmd\":\"ping\"}", "{\"cmd\":\"pong\"}"]);
    assert!(!framer.has_trailing_partial());

    let partial = framer.push(b"{\"partial\":1").unwrap();
    assert!(partial.is_empty());
    assert!(framer.has_trailing_partial());
    let done = framer.push(b"}\n").unwrap();
    assert_eq!(done, vec!["{\"partial\":1}"]);
    assert!(!framer.has_trailing_partial());

    assert!(framer.push(&[b'x'; 33]).is_err());
}

#[tokio::test]
async fn supervisor_protocol_roundtrip_and_unavailable_fails_closed() {
    let cmd = ControlCmd::Spawn {
        spec: SpawnSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo ok".into()],
            cwd: ".".into(),
            env: vec![("PATH".into(), "/usr/bin".into())],
            timeout_ms: 1000,
            cancel_grace_ms: 500,
            drain_grace_ms: 200,
        },
    };
    let encoded = serde_json::to_string(&cmd).unwrap();
    let decoded: ControlCmd = serde_json::from_str(&encoded).unwrap();
    assert!(matches!(decoded, ControlCmd::Spawn { .. }));

    let ev = SupervisorEvent::Cancelled {
        direct_child_reaped: true,
        pgid_signaled: true,
        full_tree_verified: false,
        scope: CancelScope::DirectChildAndPinnedPgid,
    };
    let ev_json = serde_json::to_string(&ev).unwrap();
    let ev_back: SupervisorEvent = serde_json::from_str(&ev_json).unwrap();
    assert_eq!(ev_back, ev);
    assert!(!CancelScope::DirectChildAndPinnedPgid.full_tree_verified());
    assert!(CancelScope::ProcessTree.full_tree_verified());
    assert!(CancelScope::NoSubprocess.full_tree_verified());

    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let res = run_shell_supervised(
        "echo ok",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &SupervisorLauncher::Unavailable,
        None,
    )
    .await;
    assert!(matches!(res, Err(ShellError::CancelUnconfirmed(_))), "{res:?}");
}

#[cfg(unix)]
fn write_mock_helper(dir: &std::path::Path, name: &str, body: &str) -> SupervisorLauncher {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join(name);
    std::fs::write(&script, body).unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();
    SupervisorLauncher::helper_binary(script)
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_helper_crash_premature_eof_returns_unconfirmed() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-crash.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
sys.exit(1)
"#,
    );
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

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_duplicate_cancel_and_unconfirmed_frame_fail_closed() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-unconfirmed.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cancel":
        w.write(json.dumps({"kind": "unconfirmed", "reason": "mock D-state child"}) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let shell_fut = run_shell_supervised(
        "sleep 5",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    match res {
        Err(ShellError::CancelUnconfirmed(msg)) => {
            assert!(msg.contains("mock D-state child"), "{msg}");
        }
        other => panic!("expected CancelUnconfirmed, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_open_stdio_after_cancelled_frame_returns_unconfirmed() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-open-stdio.py",
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
proc = subprocess.Popen(["sleep", "1.5"])
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cancel":
        w.write(json.dumps({
            "kind": "cancelled",
            "direct_child_reaped": True,
            "pgid_signaled": True,
            "full_tree_verified": False,
            "scope": "direct_child_and_pinned_pgid"
        }) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let shell_fut = run_shell_supervised(
        "sleep 5",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    match res {
        Err(ShellError::CancelUnconfirmed(msg)) => {
            assert!(msg.contains("stdio pipe remained open"), "{msg}");
        }
        other => panic!("expected CancelUnconfirmed on open stdio, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_setpgid_or_killpg_eperm_fails_closed() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-eperm.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cancel":
        w.write(json.dumps({"kind": "unconfirmed", "reason": "killpg(1234, SIGKILL) failed: Operation not permitted"}) + "\n")
        w.flush()
        sys.exit(1)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let shell_fut = run_shell_supervised(
        "sleep 5",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    match res {
        Err(ShellError::CancelUnconfirmed(msg)) => {
            assert!(msg.contains("Operation not permitted"), "{msg}");
        }
        other => panic!("expected CancelUnconfirmed on EPERM, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_reaped_without_pgid_signal_fails_closed_on_cancel() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-reap-no-sig.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cancel":
        w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": False}) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let shell_fut = run_shell_supervised(
        "sleep 5",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        Some(cancel_rx),
    );
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
    };
    let (res, ()) = tokio::join!(shell_fut, cancel_fut);
    assert!(matches!(res, Err(ShellError::CancelUnconfirmed(_))), "{res:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_early_child_exit_open_pipe_reports_unconfirmed() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-early-open-pipe.py",
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys, time
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
proc = subprocess.Popen(["sleep", "0.7"])
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
time.sleep(0.05)
w.write(json.dumps({"kind": "child_exited"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cleanup_and_reap":
        w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": True}) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let res = run_shell_supervised(
        "echo ok",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        None,
    )
    .await;
    match res {
        Err(ShellError::CancelUnconfirmed(msg)) => {
            assert!(msg.contains("stdio pipe remained open"), "{msg}");
        }
        other => panic!("expected CancelUnconfirmed on early exit + open pipe, got {other:?}"),
    }
}

#[tokio::test]
async fn driver_unavailable_supervisor_fails_closed() {
    let dir = tempdir().unwrap();
    let manifest = DriverManifest {
        id: "mock-driver".into(),
        binary: "/bin/sh".into(),
        transport: TransportKind::Pty,
        args: vec!["-c".into(), "echo ok".into()],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(SupervisorLauncher::Unavailable);
    let err = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: "hi".into(),
            resume_key: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, DriverError::Supervisor(_)), "{err:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn mock_driver_helper_crash_and_open_stdio_fail_closed() {
    let dir = tempdir().unwrap();
    let crash_launcher = write_mock_helper(
        dir.path(),
        "drv-crash.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
sys.exit(1)
"#,
    );
    let manifest = DriverManifest {
        id: "mock-crash-drv".into(),
        binary: "/bin/sh".into(),
        transport: TransportKind::Pty,
        args: vec!["-c".into(), "sleep 2".into()],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv1 = SubprocessDriver::new(manifest.clone()).with_supervisor(crash_launcher);
    let mut rx1 = drv1
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: "hi".into(),
            resume_key: None,
        })
        .await
        .unwrap();
    let mut saw_unconfirmed = false;
    while let Some(ev) = rx1.recv().await {
        if matches!(ev, DriverEvent::CancelUnconfirmed(_)) {
            saw_unconfirmed = true;
        }
    }
    assert!(saw_unconfirmed, "expected DriverEvent::CancelUnconfirmed on helper crash");
    let close_err = drv1.close().await.unwrap_err();
    assert!(matches!(close_err, DriverError::CancelUnconfirmed(_)), "{close_err:?}");

    let open_launcher = write_mock_helper(
        dir.path(),
        "drv-open-stdio.py",
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
proc = subprocess.Popen(["sleep", "1.5"])
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    cmd = json.loads(line)
    if cmd.get("cmd") == "cancel":
        w.write(json.dumps({
            "kind": "cancelled",
            "direct_child_reaped": True,
            "pgid_signaled": True,
            "full_tree_verified": False,
            "scope": "direct_child_and_pinned_pgid"
        }) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let mut drv2 = SubprocessDriver::new(manifest).with_supervisor(open_launcher);
    let mut rx2 = drv2
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: "hi".into(),
            resume_key: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let close_err2 = drv2.close().await.unwrap_err();
    assert!(matches!(close_err2, DriverError::CancelUnconfirmed(_)), "{close_err2:?}");
    let mut saw_unc2 = false;
    while let Some(ev) = rx2.recv().await {
        if matches!(ev, DriverEvent::CancelUnconfirmed(_)) {
            saw_unc2 = true;
        }
    }
    assert!(saw_unc2, "expected DriverEvent::CancelUnconfirmed on open stdio");
}

#[test]
fn supervisor_launcher_resolve_for_cli_prefers_self_subcommand() {
    match SupervisorLauncher::resolve_for_cli_binary() {
        SupervisorLauncher::SelfSubcommand { subcommand, .. } => {
            assert_eq!(subcommand, SUPERVISOR_SUBCOMMAND);
        }
        SupervisorLauncher::HelperBinary(path) => {
            assert!(path.is_file(), "env override path must exist: {}", path.display());
        }
        SupervisorLauncher::Unavailable => {
            panic!("cli binary should resolve self subcommand");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_late_cleanup_after_drain_deadline_reaped_preserves_exit_code() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-drain-reaped.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
sys.stdout.write("done\n")
sys.stdout.flush()
sys.stdout.close()
sys.stderr.close()
w.write(json.dumps({"kind": "child_exited"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": True}) + "\n")
w.flush()
sys.exit(0)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let out = run_shell_supervised(
        "echo done",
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
    assert_eq!(out.exit_code, 0);
    assert!(out.output.contains("done"), "{}", out.output);
}

#[cfg(unix)]
#[tokio::test]
async fn mock_supervisor_eperm_before_ctrl_close_surfaces_eperm_not_broken_pipe() {
    let dir = tempdir().unwrap();
    let launcher = write_mock_helper(
        dir.path(),
        "mock-late-eperm.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "child_exited"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "unconfirmed", "reason": "killpg(42, SIGKILL) failed: Operation not permitted"}) + "\n")
w.flush()
sys.exit(1)
"#,
    );
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let res = run_shell_supervised(
        "echo done",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher,
        None,
    )
    .await;
    match res {
        Err(ShellError::CancelUnconfirmed(msg)) => {
            assert!(msg.contains("Operation not permitted"), "{msg}");
        }
        other => panic!("expected EPERM CancelUnconfirmed, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mock_hook_finish_cancel_accepts_signaled_reaped_and_rejects_unsignaled_reaped() {
    let dir = tempdir().unwrap();
    let ok_launcher = write_mock_helper(
        dir.path(),
        "hook-cancel-reaped-ok.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    if json.loads(line).get("cmd") == "cancel":
        w.write(json.dumps({"kind": "reaped", "exit_code": 137, "pgid_signaled": True}) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let runner1 = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["sleep 5".into()],
        post_tool: vec![],
    })
    .with_supervisor(ok_launcher);
    let (tx1, rx1) = watch::channel(false);
    let payload1 = json!({"tool": "sh"});
    let f1 = runner1.run_pre_cancellable(&payload1, Some(rx1));
    let c1 = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = tx1.send(true);
    };
    let (r1, ()) = tokio::join!(f1, c1);
    assert!(
        matches!(r1, Err(HookError::Cancelled(CancelScope::DirectChildAndPinnedPgid))),
        "{r1:?}"
    );

    let bad_launcher = write_mock_helper(
        dir.path(),
        "hook-cancel-reaped-bad.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
for line in r:
    if json.loads(line).get("cmd") == "cancel":
        w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": False}) + "\n")
        w.flush()
        sys.exit(0)
"#,
    );
    let runner2 = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["sleep 5".into()],
        post_tool: vec![],
    })
    .with_supervisor(bad_launcher);
    let (tx2, rx2) = watch::channel(false);
    let payload2 = json!({"tool": "sh"});
    let f2 = runner2.run_pre_cancellable(&payload2, Some(rx2));
    let c2 = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = tx2.send(true);
    };
    let (r2, ()) = tokio::join!(f2, c2);
    assert!(matches!(r2, Err(HookError::CancelUnconfirmed(_))), "{r2:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn mock_hook_timeout_closed_vs_open_stdio_assertions() {
    let dir = tempdir().unwrap();
    let closed_launcher = write_mock_helper(
        dir.path(),
        "hook-timeout-closed.py",
        r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({
    "kind": "timed_out",
    "direct_child_reaped": True,
    "pgid_signaled": True,
    "full_tree_verified": False,
    "scope": "direct_child_and_pinned_pgid"
}) + "\n")
w.flush()
sys.exit(0)
"#,
    );
    let runner1 = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["sleep 20".into()],
        post_tool: vec![],
    })
    .with_supervisor(closed_launcher);
    let r1 = runner1.run_pre_cancellable(&json!({"tool": "sh"}), None).await;
    match r1 {
        Err(HookError::Blocked(msg)) => assert!(msg.contains("timed out"), "{msg}"),
        other => panic!("expected HookError::Blocked timeout, got {other:?}"),
    }

    let open_launcher = write_mock_helper(
        dir.path(),
        "hook-timeout-open.py",
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
proc = subprocess.Popen(["sleep", "1.5"])
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({
    "kind": "timed_out",
    "direct_child_reaped": True,
    "pgid_signaled": True,
    "full_tree_verified": False,
    "scope": "direct_child_and_pinned_pgid"
}) + "\n")
w.flush()
sys.exit(0)
"#,
    );
    let runner2 = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["sleep 20".into()],
        post_tool: vec![],
    })
    .with_supervisor(open_launcher);
    let r2 = runner2.run_pre_cancellable(&json!({"tool": "sh"}), None).await;
    assert!(matches!(r2, Err(HookError::CancelUnconfirmed(_))), "{r2:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn mock_pre_reaped_during_cancel_reports_cancelled_across_shell_hooks_driver() {
    let dir = tempdir().unwrap();
    let script = r#"#!/usr/bin/env python3
import json, os, sys, time
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
pid = os.fork()
if pid == 0:
    os.close(3)
    os.close(4)
    time.sleep(0.16)
    sys.exit(0)
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "child_exited"}) + "\n")
w.flush()
time.sleep(0.02)
w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": True}) + "\n")
w.flush()
sys.exit(0)
"#;
    let sh_launcher = write_mock_helper(dir.path(), "pre-reaped-sh.py", script);
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let sh_fut = run_shell_supervised(
        "echo ok",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &sh_launcher,
        Some(cancel_rx),
    );
    let sh_cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = cancel_tx.send(true);
    };
    let (sh_res, ()) = tokio::join!(sh_fut, sh_cancel);
    assert!(
        matches!(
            sh_res,
            Err(ShellError::Cancelled(CancelScope::DirectChildAndPinnedPgid))
        ),
        "{sh_res:?}"
    );

    let hk_launcher = write_mock_helper(dir.path(), "pre-reaped-hk.py", script);
    let runner = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["echo ok".into()],
        post_tool: vec![],
    })
    .with_supervisor(hk_launcher);
    let (hk_tx, hk_rx) = watch::channel(false);
    let hk_payload = json!({"tool": "sh"});
    let hk_fut = runner.run_pre_cancellable(&hk_payload, Some(hk_rx));
    let hk_cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = hk_tx.send(true);
    };
    let (hk_res, ()) = tokio::join!(hk_fut, hk_cancel);
    assert!(
        matches!(
            hk_res,
            Err(HookError::Cancelled(CancelScope::DirectChildAndPinnedPgid))
        ),
        "{hk_res:?}"
    );

    let drv_launcher = write_mock_helper(dir.path(), "pre-reaped-drv.py", script);
    let manifest = DriverManifest {
        id: "test-pre-reaped".into(),
        binary: "python3".into(),
        transport: TransportKind::Pty,
        args: vec![],
        auth_boundary: AuthBoundary::OfficialCliNative,
        supports_resume: false,
        supports_steer: false,
        supports_usage: false,
        zero_idle_reap: true,
    };
    let mut drv = SubprocessDriver::new(manifest).with_supervisor(drv_launcher);
    let mut rx = drv
        .run_once(DriverSessionSpec {
            cwd: dir.path().to_path_buf(),
            mode: InjectionMode::Native,
            prompt: String::new(),
            resume_key: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drv.close().await.unwrap();
    let mut saw_cancelled = false;
    while let Some(ev) = rx.recv().await {
        if matches!(
            ev,
            DriverEvent::Cancelled {
                scope: CancelScope::DirectChildAndPinnedPgid,
                ..
            }
        ) {
            saw_cancelled = true;
        }
    }
    assert!(saw_cancelled);
}

#[cfg(unix)]
#[tokio::test]
async fn mock_shell_and_hooks_handle_top_level_reaped_signaled_and_unsignaled() {
    let dir = tempdir().unwrap();
    let ok_script = r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": True}) + "\n")
w.flush()
sys.exit(0)
"#;
    let bad_script = r#"#!/usr/bin/env python3
import json, os, sys
r = os.fdopen(3, "r", buffering=1)
w = os.fdopen(4, "w", buffering=1)
_ = json.loads(r.readline())
w.write(json.dumps({"kind": "spawned"}) + "\n")
w.flush()
w.write(json.dumps({"kind": "reaped", "exit_code": 0, "pgid_signaled": False}) + "\n")
w.flush()
sys.exit(0)
"#;
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let sh_ok = run_shell_supervised(
        "echo ok",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &write_mock_helper(dir.path(), "reaped-ok.py", ok_script),
        None,
    )
    .await
    .unwrap();
    assert_eq!(sh_ok.exit_code, 0);

    let sh_bad = run_shell_supervised(
        "echo bad",
        &gate,
        5,
        SandboxConfig::None,
        &blobs,
        None,
        &write_mock_helper(dir.path(), "reaped-bad.py", bad_script),
        None,
    )
    .await;
    assert!(matches!(sh_bad, Err(ShellError::CancelUnconfirmed(_))), "{sh_bad:?}");

    let hk_payload = json!({"tool": "sh"});
    let hk_ok = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["echo ok".into()],
        post_tool: vec![],
    })
    .with_supervisor(write_mock_helper(dir.path(), "hk-reaped-ok.py", ok_script))
    .run_pre_cancellable(&hk_payload, None)
    .await;
    assert!(hk_ok.is_ok(), "{hk_ok:?}");

    let hk_bad = HookRunner::from_config(HooksConfig {
        pre_tool: vec!["echo bad".into()],
        post_tool: vec![],
    })
    .with_supervisor(write_mock_helper(dir.path(), "hk-reaped-bad.py", bad_script))
    .run_pre_cancellable(&hk_payload, None)
    .await;
    assert!(matches!(hk_bad, Err(HookError::CancelUnconfirmed(_))), "{hk_bad:?}");
}

#[test]
fn reaped_event_decodes_legacy_json_without_lingering_as_zero() {
    let legacy: SupervisorEvent =
        serde_json::from_str(r#"{"kind":"reaped","exit_code":7,"pgid_signaled":true}"#).unwrap();
    assert_eq!(
        legacy,
        SupervisorEvent::Reaped {
            exit_code: 7,
            pgid_signaled: true,
            lingering: 0,
        }
    );
    let modern = SupervisorEvent::Reaped {
        exit_code: 0,
        pgid_signaled: true,
        lingering: 3,
    };
    let wire = serde_json::to_string(&modern).unwrap();
    assert!(wire.contains("\"lingering\":3"), "{wire}");
    assert_eq!(serde_json::from_str::<SupervisorEvent>(&wire).unwrap(), modern);
}
