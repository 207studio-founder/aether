#![cfg(target_os = "macos")]

use aether_core::BlobStore;
use aether_exec::{
    run_shell_supervised, PolicyGate, SandboxConfig, SandboxPolicy, ShellOutcome,
    SupervisorLauncher,
};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn helper_launcher() -> SupervisorLauncher {
    SupervisorLauncher::helper_binary(PathBuf::from(env!("CARGO_BIN_EXE_aether-supervisor")))
}

async fn run_ro(gate: &PolicyGate, blobs: &BlobStore, cmd: &str) -> ShellOutcome {
    run_shell_supervised(
        cmd,
        gate,
        10,
        SandboxConfig::MacOsSeatbelt,
        blobs,
        None,
        &helper_launcher(),
        None,
    )
    .await
    .unwrap()
}

fn assert_denied(out: &ShellOutcome) {
    assert_ne!(out.exit_code, 0, "{out:?}");
    assert!(out.output.contains("Operation not permitted"), "{}", out.output);
}

fn assert_root_intact(scratch: &Path) {
    let meta = std::fs::symlink_metadata(scratch).unwrap();
    assert!(meta.file_type().is_dir(), "scratch root must stay a real directory");
    assert_eq!(scratch.canonicalize().unwrap(), scratch);
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
}

#[tokio::test]
async fn readonly_scratch_root_is_pinned_while_contents_stay_writable() {
    let dir = tempdir().unwrap();
    let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);

    let probe = run_ro(&gate, &blobs, "printf %s \"$TMPDIR\"").await;
    let scratch = PathBuf::from(probe.output.trim());
    assert!(scratch.is_absolute(), "{scratch:?}");
    assert_root_intact(&scratch);

    let writes = run_ro(
        &gate,
        &blobs,
        "echo plain > \"$TMPDIR/plain.txt\" && mkdir \"$TMPDIR/sub\" && echo nested > \"$TMPDIR/sub/n.txt\" \
         && mv \"$TMPDIR/plain.txt\" \"$TMPDIR/renamed.txt\" && f=$(mktemp) && echo m > \"$f\" \
         && d=$(mktemp -d) && touch \"$d/in\" && rm \"$TMPDIR/renamed.txt\" && rm -rf \"$d\" \
         && /bin/zsh -fc 'cat <<EOF\nzsh-heredoc-ok\nEOF' && echo writes-ok",
    )
    .await;
    assert_eq!(writes.exit_code, 0, "{writes:?}");
    assert!(writes.output.contains("zsh-heredoc-ok"), "{}", writes.output);
    assert!(writes.output.contains("writes-ok"), "{}", writes.output);
    assert!(scratch.join("sub/n.txt").exists());
    assert_root_intact(&scratch);

    let rm_rf = run_ro(&gate, &blobs, "rm -rf \"$TMPDIR\"").await;
    assert_denied(&rm_rf);
    assert_root_intact(&scratch);

    let rmdir = run_ro(&gate, &blobs, "rmdir \"$TMPDIR\"").await;
    assert_denied(&rmdir);
    assert_root_intact(&scratch);

    let renamed = run_ro(&gate, &blobs, "mv \"$TMPDIR\" \"$TMPDIR.moved\"").await;
    assert_denied(&renamed);
    assert!(!PathBuf::from(format!("{}.moved", scratch.display())).exists());
    assert_root_intact(&scratch);

    let swapped = run_ro(
        &gate,
        &blobs,
        "mv \"$TMPDIR\" \"$TMPDIR.moved\" && ln -s /tmp \"$TMPDIR\"",
    )
    .await;
    assert_denied(&swapped);
    assert_root_intact(&scratch);

    let py_rename = run_ro(
        &gate,
        &blobs,
        "python3 -c 'import os,sys; os.rename(sys.argv[1], sys.argv[1] + \".moved\")' \"$TMPDIR\" 2>&1",
    )
    .await;
    assert_ne!(py_rename.exit_code, 0, "{py_rename:?}");
    assert!(py_rename.output.contains("Operation not permitted"), "{}", py_rename.output);
    assert_root_intact(&scratch);

    let py_swap = run_ro(
        &gate,
        &blobs,
        "ln -s /tmp \"$TMPDIR/hop\" && python3 -c 'import os,sys; os.replace(sys.argv[1] + \"/hop\", sys.argv[1])' \"$TMPDIR\" 2>&1",
    )
    .await;
    assert_ne!(py_swap.exit_code, 0, "{py_swap:?}");
    assert_root_intact(&scratch);
    assert!(std::fs::symlink_metadata(scratch.join("hop")).unwrap().file_type().is_symlink());

    let chmod = run_ro(&gate, &blobs, "chmod 777 \"$TMPDIR\"").await;
    assert_denied(&chmod);
    assert_root_intact(&scratch);

    let after = run_ro(
        &gate,
        &blobs,
        "echo still-writable > \"$TMPDIR/after.txt\" && cat \"$TMPDIR/after.txt\" && printf %s \"$TMPDIR\"",
    )
    .await;
    assert_eq!(after.exit_code, 0, "{after:?}");
    assert!(after.output.contains("still-writable"), "{}", after.output);
    assert!(after.output.ends_with(scratch.to_str().unwrap()), "{}", after.output);

    let outside = run_ro(&gate, &blobs, "touch /tmp/aether-pin-e2e-outside").await;
    assert_denied(&outside);
    assert!(!Path::new("/tmp/aether-pin-e2e-outside").exists());
}
