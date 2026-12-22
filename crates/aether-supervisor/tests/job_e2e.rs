#![cfg(windows)]

use aether_core::BlobStore;
use aether_exec::{
    probe_host_shell, run_shell_supervised, run_shell_supervised_full,
    wrap_child_in_kill_on_close_job, CancelScope, ControlCmd, PolicyError, PolicyGate,
    SandboxConfig, SandboxPolicy, ShellError, SpawnSpec, SupervisedProcess, SupervisorEvent,
    SupervisorLauncher, WorkspaceSnapshotter,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn launcher() -> SupervisorLauncher {
    SupervisorLauncher::helper_binary(PathBuf::from(env!("CARGO_BIN_EXE_aether-supervisor")))
}

fn cmd_exe() -> String {
    std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string())
}

fn cmd_spec(dir: &Path, script: &str, timeout_ms: u64) -> SpawnSpec {
    SpawnSpec {
        program: cmd_exe(),
        args: vec![
            "/D".into(),
            "/S".into(),
            "/C".into(),
            format!("\"{script}\""),
        ],
        cwd: dir.display().to_string(),
        env: std::env::vars().collect(),
        timeout_ms,
        cancel_grace_ms: 3000,
        drain_grace_ms: 300,
    }
}

const BACKGROUND_MARKER: &str =
    r#"start "" /B cmd /D /C "ping -n 5 127.0.0.1 >NUL & echo leaked>leaked.txt""#;
const LONG_WAIT: &str = "ping -n 40 127.0.0.1 >NUL";

fn background_then_wait() -> String {
    format!("{BACKGROUND_MARKER} & {LONG_WAIT}")
}

fn background_then_exit() -> String {
    format!("{BACKGROUND_MARKER} & echo started")
}

async fn next(sup: &mut SupervisedProcess) -> SupervisorEvent {
    tokio::time::timeout(Duration::from_secs(15), sup.next_event())
        .await
        .expect("timed out waiting for supervisor event")
        .expect("supervisor event error")
        .expect("supervisor ended without an event")
}

async fn marker_never_appears(dir: &Path) {
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(
        !dir.join("leaked.txt").exists(),
        "background descendant survived and wrote its marker"
    );
}

fn posix_available() -> bool {
    probe_host_shell().kind == "posix_sh"
}

fn portable(cmd_syntax: &str, posix_syntax: &str) -> String {
    if posix_available() {
        posix_syntax.to_string()
    } else {
        cmd_syntax.to_string()
    }
}

fn blobs_in(dir: &Path) -> BlobStore {
    BlobStore::new(dir.join("blobs")).unwrap()
}

#[tokio::test]
async fn background_child_is_reaped_after_normal_exit() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), &background_then_exit(), 0), false)
        .await
        .unwrap();
    assert_eq!(next(&mut sup).await, SupervisorEvent::ChildExited);
    match next(&mut sup).await {
        SupervisorEvent::Reaped {
            exit_code,
            pgid_signaled,
            lingering,
        } => {
            assert_eq!(exit_code, 0);
            assert!(pgid_signaled);
            assert!(lingering >= 1, "lingering={lingering}");
        }
        other => panic!("expected Reaped, got {other:?}"),
    }
    assert!(sup.next_event().await.unwrap().is_none());
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn clean_exit_reports_zero_lingering_and_exit_code() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), "exit 7", 0), false)
        .await
        .unwrap();
    assert_eq!(next(&mut sup).await, SupervisorEvent::ChildExited);
    assert_eq!(
        next(&mut sup).await,
        SupervisorEvent::Reaped {
            exit_code: 7,
            pgid_signaled: true,
            lingering: 0,
        }
    );
}

#[tokio::test]
async fn cancel_terminates_the_whole_job_and_verifies_the_tree() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), &background_then_wait(), 0), false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    sup.send_cancel_once().await.unwrap();
    assert_eq!(
        next(&mut sup).await,
        SupervisorEvent::Cancelled {
            direct_child_reaped: true,
            pgid_signaled: true,
            full_tree_verified: true,
            scope: CancelScope::ProcessTree,
        }
    );
    assert!(started.elapsed() < Duration::from_secs(8));
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn duplicate_cancel_is_idempotent_and_late_commands_fail_closed() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), LONG_WAIT, 0), false)
        .await
        .unwrap();
    sup.send_cancel_once().await.unwrap();
    sup.send_cancel_once().await.unwrap();
    assert!(matches!(
        next(&mut sup).await,
        SupervisorEvent::Cancelled { full_tree_verified: true, .. }
    ));
    assert!(sup.next_event().await.unwrap().is_none());
    assert!(sup.send_cmd(&ControlCmd::Cancel).await.is_err());
    assert!(sup.send_cmd(&ControlCmd::KillGroup).await.is_err());
    sup.send_cancel_once().await.unwrap();
}

#[tokio::test]
async fn timeout_kills_the_job_inside_next_event() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), &background_then_wait(), 800), false)
        .await
        .unwrap();
    let started = Instant::now();
    assert_eq!(
        next(&mut sup).await,
        SupervisorEvent::TimedOut {
            direct_child_reaped: true,
            pgid_signaled: true,
            full_tree_verified: true,
            scope: CancelScope::ProcessTree,
        }
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(sup.next_event().await.unwrap().is_none());
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn kill_group_then_cleanup_reports_signaled_reap() {
    let dir = tempdir().unwrap();
    let mut sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), &background_then_exit(), 0), false)
        .await
        .unwrap();
    assert_eq!(next(&mut sup).await, SupervisorEvent::ChildExited);
    sup.send_cmd(&ControlCmd::KillGroup).await.unwrap();
    sup.send_cmd(&ControlCmd::CleanupAndReap).await.unwrap();
    assert!(matches!(
        next(&mut sup).await,
        SupervisorEvent::Reaped { exit_code: 0, pgid_signaled: true, .. }
    ));
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn dropping_the_supervised_process_kills_descendants() {
    let dir = tempdir().unwrap();
    let sup = SupervisedProcess::spawn(&launcher(), cmd_spec(dir.path(), &background_then_wait(), 0), false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(sup);
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn dropping_a_running_shell_future_kills_descendants() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let script = portable(
        &format!("{BACKGROUND_MARKER} & {LONG_WAIT}"),
        "(ping -n 5 127.0.0.1 >/dev/null; echo leaked > leaked.txt) & ping -n 40 127.0.0.1 >/dev/null",
    );
    let helper = launcher();
    let run = run_shell_supervised(&script, &gate, 60, SandboxConfig::None, &blobs, None, &helper, None);
    let outcome = tokio::time::timeout(Duration::from_millis(1500), run).await;
    assert!(outcome.is_err(), "command should still be running when the future is dropped");
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn shell_timeout_returns_timeout_and_leaves_no_descendants() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let script = portable(
        &format!("{BACKGROUND_MARKER} & {LONG_WAIT}"),
        "(ping -n 5 127.0.0.1 >/dev/null; echo leaked > leaked.txt) & ping -n 40 127.0.0.1 >/dev/null",
    );
    let err = run_shell_supervised(&script, &gate, 2, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ShellError::TimedOut(2) | ShellError::TimedOutWithPartial { secs: 2, .. }),
        "{err:?}"
    );
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn shell_success_reaps_silent_background_descendant() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let script = portable(
        &background_then_exit(),
        "(ping -n 5 127.0.0.1 >/dev/null; echo leaked > leaked.txt) & echo started",
    );
    let out = run_shell_supervised(&script, &gate, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.output);
    assert!(out.output.contains("started"), "{}", out.output);
    assert!(out.reaped_background >= 1, "{}", out.output);
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn shell_cancel_returns_process_tree_scope() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let (tx, rx) = tokio::sync::watch::channel(false);
    let script = portable(LONG_WAIT, "ping -n 40 127.0.0.1 >/dev/null");
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let _ = tx.send(true);
    });
    let err = run_shell_supervised(&script, &gate, 60, SandboxConfig::None, &blobs, None, &launcher(), Some(rx))
        .await
        .unwrap_err();
    canceller.await.unwrap();
    assert!(
        matches!(err, ShellError::Cancelled(CancelScope::ProcessTree)),
        "{err:?}"
    );
}

#[tokio::test]
async fn spawn_failure_and_unavailable_launcher_fail_closed() {
    let dir = tempdir().unwrap();
    let mut missing = cmd_spec(dir.path(), "exit 0", 0);
    missing.program = dir.path().join("does-not-exist.exe").display().to_string();
    let err = SupervisedProcess::spawn(&launcher(), missing, false)
        .await
        .err()
        .expect("missing program must not spawn");
    assert!(err.contains("spawn supervised child"), "{err}");

    let err = SupervisedProcess::spawn(
        &SupervisorLauncher::Unavailable,
        cmd_spec(dir.path(), "exit 0", 0),
        false,
    )
    .await
    .err()
    .expect("Unavailable launcher must not spawn");
    assert!(err.contains("unavailable"), "{err}");

    let blobs = blobs_in(dir.path());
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

    let mut cmd = tokio::process::Command::new(dir.path().join("also-missing.exe"));
    assert!(wrap_child_in_kill_on_close_job(&mut cmd, 0).is_err());
}

#[tokio::test]
async fn wrap_child_in_kill_on_close_job_kills_the_tree_on_guard_drop() {
    let mut cmd = tokio::process::Command::new(cmd_exe());
    cmd.args(["/D", "/C", LONG_WAIT])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, guard) = wrap_child_in_kill_on_close_job(&mut cmd, 0).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_processes().unwrap() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(guard.active_processes().unwrap() >= 2);
    assert!(child.try_wait().unwrap().is_none());
    drop(guard);
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("child must die when the job handle closes")
        .unwrap();
}

#[tokio::test]
async fn extra_creation_flags_are_or_ed_with_create_suspended() {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = tokio::process::Command::new(cmd_exe());
    cmd.args(["/D", "/C", "exit 9"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, _guard) = wrap_child_in_kill_on_close_job(&mut cmd, CREATE_NO_WINDOW).unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("child resumed and exited")
        .unwrap();
    assert_eq!(status.code(), Some(9));
}

#[tokio::test]
async fn shell_quoting_round_trips_hostile_characters_through_sh() {
    if !posix_available() {
        return;
    }
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    std::fs::write(dir.path().join("b.txt"), "y").unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    for payload in [
        "quote\"inside",
        "back\\slash",
        "a\\\\b",
        "\\\\srv\\share",
        "\\\\\\\\",
        "x\\\\y \\\\\\\\srv\\share\\dir",
        "trailing\\",
        "star * glob",
        "at @sign",
        "percent %PATH% %s",
        "multi\nline\nvalue",
        "한국어 테스트",
        "all \" \\ * @ % ^ & | < > done",
    ] {
        let cmd = format!("printf '%s' '{payload}'");
        let out = run_shell_supervised(&cmd, &gate, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0, "{payload}: {}", out.output);
        assert_eq!(out.output.trim_end(), payload, "round trip of {payload:?}");
    }
}

#[tokio::test]
async fn posix_sh_double_backslash_payloads_survive_unquoted_and_double_quoted_forms() {
    if !posix_available() {
        return;
    }
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    for (cmd, want) in [
        (r"printf '%s' 'a\\b'", r"a\\b"),
        (r"printf '%s' '\\srv\share'", r"\\srv\share"),
        (r#"printf '%s' "a\\b""#, r"a\b"),
        (r"printf '%s' a\\b", r"a\b"),
        (r"printf '%s' \\\\srv", r"\\srv"),
    ] {
        let out = run_shell_supervised(cmd, &gate, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0, "{cmd}: {}", out.output);
        assert_eq!(out.output.trim_end(), want, "{cmd}");
    }
}

#[tokio::test]
async fn posix_sh_command_env_var_is_not_visible_to_user_commands() {
    if !posix_available() {
        return;
    }
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let out = run_shell_supervised(
        "printf '%s' \"${AETHER_SH_CMD-unset}\"",
        &gate,
        30,
        SandboxConfig::None,
        &blobs,
        None,
        &launcher(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.output.trim_end(), "unset", "{}", out.output);
    let exit = run_shell_supervised("exit 5", &gate, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap();
    assert_eq!(exit.exit_code, 5, "{}", exit.output);
}

#[tokio::test]
async fn read_only_blocks_backslash_escaped_command_names_before_spawning() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    for cmd in [r"r\m -rf x", r"g\it commit", r"p\ython -c 1", r"c\p a b", r"C:\tools\rm.exe x"] {
        let err = run_shell_supervised(cmd, &ro, 5, SandboxConfig::None, &blobs, None, &launcher(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ShellError::Policy(PolicyError::ReadOnlyViolation(_))),
            "{cmd}: {err:?}"
        );
    }
}

#[tokio::test]
async fn cmd_fallback_runs_workspace_commands_and_refuses_read_only() {
    let probe = probe_host_shell();
    if probe.kind != "cmd" {
        return;
    }
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let ww = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let out = run_shell_supervised("echo cmd-ran", &ww, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap();
    assert!(out.output.contains("cmd-ran"), "{}", out.output);
    assert!(out.output.contains("POSIX sh not found"), "{}", out.output);
    assert!(!probe.readonly_supported);

    let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    let err = run_shell_supervised("echo hi", &ro, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ShellError::Policy(PolicyError::ReadOnlyViolation(m)) if m.contains("cmd.exe")),
        "{err:?}"
    );
}

#[tokio::test]
async fn read_only_blocks_windows_paths_and_shells_before_spawning() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
    for cmd in [
        r"C:\tools\rm.exe x",
        r#""C:\tools\rm.exe" x"#,
        "cmd.exe /c dir",
        "powershell -c ls",
        "del x",
    ] {
        let err = run_shell_supervised(cmd, &ro, 5, SandboxConfig::None, &blobs, None, &launcher(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ShellError::Policy(PolicyError::ReadOnlyViolation(_))),
            "{cmd}: {err:?}"
        );
    }
}

#[tokio::test]
async fn nul_bytes_and_oversized_commands_are_rejected_with_a_hint() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let nul = run_shell_supervised("echo a\0b", &gate, 5, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap_err();
    assert!(matches!(&nul, ShellError::Io(e) if e.to_string().contains("NUL")), "{nul:?}");
    let huge = format!("echo {}", "x".repeat(40_000));
    let err = run_shell_supervised(&huge, &gate, 5, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ShellError::Io(e) if e.to_string().contains("hint")),
        "{err:?}"
    );
}

#[tokio::test]
async fn verbatim_workspace_prefix_is_stripped_from_env_and_cwd() {
    let dir = tempdir().unwrap();
    let verbatim = dir.path().canonicalize().unwrap();
    assert!(verbatim.display().to_string().starts_with(r"\\?\"));
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(&verbatim, SandboxPolicy::WorkspaceWrite);
    let script = portable("echo %AETHER_WORKSPACE%", "echo \"$AETHER_WORKSPACE\"");
    let out = run_shell_supervised(&script, &gate, 30, SandboxConfig::None, &blobs, None, &launcher(), None)
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.output);
    assert!(!out.output.contains(r"\\?\"), "{}", out.output);
    assert!(out.output.contains(':'), "{}", out.output);
}

#[test]
fn host_shell_probe_is_consistent_on_windows() {
    let probe = probe_host_shell();
    assert!(matches!(probe.kind, "posix_sh" | "cmd"), "{probe:?}");
    assert!(probe.path.is_some());
    assert_eq!(probe.readonly_supported, probe.kind == "posix_sh");
}

fn make_junction(link: &Path, target: &Path) {
    let status = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");
}

#[test]
fn snapshot_skips_junctions_and_restore_never_touches_them() {
    let root = tempdir().unwrap();
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious.txt"), "precious").unwrap();

    let ws = root.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("keep.txt"), "v1").unwrap();
    std::fs::write(ws.join("swapped"), "was-a-file").unwrap();
    make_junction(&ws.join("jlink"), &outside);

    let mut snap = WorkspaceSnapshotter::new("junction-test");
    assert!(snap.capture(&ws, "cp").unwrap());

    std::fs::write(ws.join("keep.txt"), "corrupted").unwrap();
    std::fs::write(ws.join("extra.txt"), "junk").unwrap();
    std::fs::remove_file(ws.join("swapped")).unwrap();
    make_junction(&ws.join("swapped"), &outside);
    make_junction(&ws.join("extra-junction"), &outside);

    snap.restore(&ws, "cp").unwrap();

    assert_eq!(std::fs::read_to_string(ws.join("keep.txt")).unwrap(), "v1");
    assert!(!ws.join("extra.txt").exists());
    for name in ["jlink", "swapped", "extra-junction"] {
        let meta = std::fs::symlink_metadata(ws.join(name)).unwrap();
        assert!(meta.is_dir() || meta.file_type().is_symlink(), "{name} must survive restore");
        assert!(ws.join(name).join("precious.txt").exists(), "{name} must still point at outside");
    }
    assert_eq!(std::fs::read_to_string(outside.join("precious.txt")).unwrap(), "precious");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);

    for name in ["jlink", "swapped", "extra-junction"] {
        std::fs::remove_dir(ws.join(name)).unwrap();
    }
}

fn spawn_uncontained_cmd(dir: &Path, script: &str) -> tokio::process::Child {
    let mut cmd = tokio::process::Command::new(cmd_exe());
    cmd.current_dir(dir)
        .raw_arg("/D")
        .raw_arg("/S")
        .raw_arg("/C")
        .raw_arg(format!("\"{script}\""))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().unwrap()
}

#[tokio::test]
async fn escaped_descendant_tree_outside_job_is_terminated_and_verified() {
    let dir = tempdir().unwrap();
    let mut job_cmd = tokio::process::Command::new(cmd_exe());
    job_cmd
        .args(["/D", "/C", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut job_child, guard) = wrap_child_in_kill_on_close_job(&mut job_cmd, 0).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), job_child.wait())
        .await
        .expect("in-job child exited")
        .unwrap();

    let mut escaped_root = spawn_uncontained_cmd(dir.path(), &background_then_wait());
    let escaped_pid = escaped_root.id().unwrap();
    assert!(guard.track_root_pid(escaped_pid));

    let deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_tree_processes().unwrap() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(guard.active_processes().unwrap(), 0);
    let active = guard.active_tree_processes().unwrap();
    assert!(
        active >= 2,
        "escaped root and descendant must be tracked (active={active}, root_status={:?})",
        escaped_root.try_wait().unwrap()
    );

    guard.terminate_all(1).unwrap();
    tokio::time::timeout(Duration::from_secs(10), escaped_root.wait())
        .await
        .expect("escaped root must die on terminate_all")
        .unwrap();

    let zero_deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_tree_processes().unwrap() > 0 && Instant::now() < zero_deadline {
        let _ = guard.terminate_escaped_descendants(1);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(guard.active_tree_processes().unwrap(), 0);
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn escaped_grandchild_surviving_after_root_exits_is_terminated() {
    let dir = tempdir().unwrap();
    let mut job_cmd = tokio::process::Command::new(cmd_exe());
    job_cmd
        .args(["/D", "/C", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut job_child, guard) = wrap_child_in_kill_on_close_job(&mut job_cmd, 0).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), job_child.wait())
        .await
        .expect("in-job child exited")
        .unwrap();

    let mut escaped_root = spawn_uncontained_cmd(dir.path(), &background_then_exit());
    let escaped_pid = escaped_root.id().unwrap();
    assert!(guard.track_root_pid(escaped_pid));

    let _ = tokio::time::timeout(Duration::from_secs(10), escaped_root.wait())
        .await
        .expect("escaped root exited")
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_tree_processes().unwrap() < 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(guard.active_processes().unwrap(), 0);
    assert!(
        guard.active_tree_processes().unwrap() >= 1,
        "escaped grandchild must remain tracked after root exits"
    );

    guard.terminate_all(1).unwrap();
    let zero_deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_tree_processes().unwrap() > 0 && Instant::now() < zero_deadline {
        let _ = guard.terminate_escaped_descendants(1);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(guard.active_tree_processes().unwrap(), 0);
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn dropping_job_guard_kills_tracked_escaped_descendants() {
    let dir = tempdir().unwrap();
    let mut job_cmd = tokio::process::Command::new(cmd_exe());
    job_cmd
        .args(["/D", "/C", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut job_child, guard) = wrap_child_in_kill_on_close_job(&mut job_cmd, 0).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), job_child.wait())
        .await
        .expect("in-job child exited")
        .unwrap();

    let mut escaped_root = spawn_uncontained_cmd(dir.path(), &background_then_wait());
    let escaped_pid = escaped_root.id().unwrap();
    assert!(guard.track_root_pid(escaped_pid));

    let deadline = Instant::now() + Duration::from_secs(5);
    while guard.active_tree_processes().unwrap() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let active = guard.active_tree_processes().unwrap();
    assert!(
        active >= 2,
        "expected >=2 active escaped processes, got {active} (root_status={:?})",
        escaped_root.try_wait().unwrap()
    );

    drop(guard);
    tokio::time::timeout(Duration::from_secs(10), escaped_root.wait())
        .await
        .expect("escaped root must die on guard drop")
        .unwrap();
    marker_never_appears(dir.path()).await;
}

#[tokio::test]
async fn shell_child_path_demotes_windows_apps_behind_native_dirs() {
    let dir = tempdir().unwrap();
    let blobs = blobs_in(dir.path());
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
    let base_path = std::env::var("PATH").unwrap_or_default();
    let custom_path = format!(
        r"C:\Users\demo\AppData\Local\Microsoft\WindowsApps;C:\AetherNativeProbe;{base_path}"
    );
    let script = portable("echo %PATH%", "printf '%s' \"$PATH\"");
    let out = run_shell_supervised_full(
        &script,
        &gate,
        None,
        Some(30),
        SandboxConfig::None,
        &blobs,
        None,
        &launcher(),
        None,
        None,
        &[("PATH".into(), custom_path)],
        &[],
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.output);
    let lower = out.output.to_ascii_lowercase();
    let native_pos = lower
        .find("aethernativeprobe")
        .expect("native probe path missing");
    let apps_pos = lower
        .find("windowsapps")
        .expect("windowsapps path missing");
    assert!(
        native_pos < apps_pos,
        "WindowsApps must be demoted behind native dirs: {}",
        out.output
    );
}
