#![cfg(target_os = "macos")]

use aether_core::BlobStore;
use aether_exec::{
    run_shell_supervised, PolicyGate, SandboxConfig, SandboxPolicy, ShellOutcome,
    SupervisorLauncher,
};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn helper_launcher() -> SupervisorLauncher {
    SupervisorLauncher::helper_binary(PathBuf::from(env!("CARGO_BIN_EXE_aether-supervisor")))
}

async fn run(gate: &PolicyGate, blobs: &BlobStore, cmd: &str) -> ShellOutcome {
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

fn sh_quote(p: &Path) -> String {
    format!("'{}'", p.display())
}

#[tokio::test]
async fn seatbelt_keeps_read_roots_read_only_and_scratch_opt_in_writable() {
    let dir = tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ws = root.join("ws");
    let refs = root.join("refs");
    let scratch = root.join("scratch");
    for d in [&ws, &refs, &scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(refs.join("ref.txt"), "ref-content").unwrap();
    let blobs = BlobStore::new(root.join("blobs")).unwrap();

    let plain_ro = PolicyGate::new(&ws, SandboxPolicy::ReadOnly);
    let denied = run(&plain_ro, &blobs, &format!("touch {}/implicit", sh_quote(&scratch))).await;
    assert_ne!(denied.exit_code, 0, "{denied:?}");
    assert!(!scratch.join("implicit").exists());

    for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
        let gate = PolicyGate::new(&ws, policy)
            .with_operator_roots(vec![refs.clone()], Some(scratch.clone()));
        let read = run(&gate, &blobs, &format!("cat {}/ref.txt", sh_quote(&refs))).await;
        assert_eq!(read.exit_code, 0, "{policy:?}: {read:?}");
        assert!(read.output.contains("ref-content"), "{policy:?}: {}", read.output);

        let write_ref = run(&gate, &blobs, &format!("touch {}/mutated", sh_quote(&refs))).await;
        assert_ne!(write_ref.exit_code, 0, "{policy:?}: {write_ref:?}");
        assert!(write_ref.output.contains("Operation not permitted"), "{policy:?}: {}", write_ref.output);
        assert!(!refs.join("mutated").exists(), "{policy:?}");

        let marker = format!("built-{policy:?}");
        let build = run(
            &gate,
            &blobs,
            &format!("mkdir -p \"$AETHER_WRITE_SCRATCH/target\" && echo ok > \"$AETHER_WRITE_SCRATCH/target/{marker}\""),
        )
        .await;
        assert_eq!(build.exit_code, 0, "{policy:?}: {build:?}");
        assert!(scratch.join("target").join(&marker).exists(), "{policy:?}");
    }
}
