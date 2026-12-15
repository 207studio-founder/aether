pub mod compact;
pub mod driver;
pub mod executor;
pub mod hooks;
pub mod patch;
pub mod policy;
pub mod sandbox;
pub mod shell;

pub use compact::{compact_cargo_text, compact_git_diff_text, compact_rg_text, compact_shell_output};
pub use driver::{
    builtin_manifests, compose_prompt, parse_transport_line, verify_native_zero_tax, AuthBoundary,
    DriverCapabilities, DriverError, DriverEvent, DriverManifest, DriverSessionSpec,
    InjectionMode, SubprocessDriver, TransportKind,
};
pub use executor::{ExecContext, ToolExecutor};
pub use hooks::{HookError, HookRunner, HooksConfig};
pub use patch::{apply_patch, line_hash2, read_hashlines, PatchError, PatchOp, PatchOutcome};
pub use policy::{PolicyError, PolicyGate, SandboxPolicy};
pub use sandbox::{
    build_macos_sbpl, build_macos_sbpl_with_vault, macos_seatbelt_available, sanitize_sbpl_path,
    SandboxConfig, SandboxError,
};
pub use shell::{run_shell, ShellError, ShellOutcome};

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::{BlobStore, SessionTree, TaskState, ToolCall, ToolReceiptLedger};
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::tempdir;

    fn make_executor(dir: &std::path::Path, policy: SandboxPolicy, hooks: HooksConfig) -> ToolExecutor {
        let blobs = BlobStore::new(dir.join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(dir.join("sessions"), "test").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(dir.join("receipts.jsonl")).unwrap();
        let state = TaskState::new("task-1", "test goal");
        let ctx = Arc::new(ExecContext::new(
            dir,
            policy,
            SandboxConfig::None,
            HookRunner::from_config(hooks),
            blobs,
            tree,
            ledger,
            state,
            "att_test".into(),
        ));
        ToolExecutor::new(ctx)
    }

    #[test]
    fn patch_hashlines_read_spill_and_hash_replace_work_atomically() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

        let sample = "fn alpha() {\n    let x = 1;\n    x + 1\n}\n";
        apply_patch(
            &gate,
            &PatchOp::Write {
                path: "src.rs".into(),
                content: sample.into(),
            },
            &blobs,
        )
        .unwrap();

        let read_out = apply_patch(
            &gate,
            &PatchOp::Read {
                path: "src.rs".into(),
                start_line: None,
                end_line: None,
            },
            &blobs,
        )
        .unwrap();
        let h2 = line_hash2("    let x = 1;");
        assert!(read_out.output.contains(&format!("2:{h2}|    let x = 1;")));

        let bad = apply_patch(
            &gate,
            &PatchOp::HashReplace {
                path: "src.rs".into(),
                start_line: 2,
                start_hash: "ff".into(),
                end_line: 2,
                end_hash: h2.clone(),
                content: "    let x = 2;".into(),
            },
            &blobs,
        );
        assert!(matches!(bad, Err(PatchError::HashMismatch { line: 2, .. })));

        apply_patch(
            &gate,
            &PatchOp::HashReplace {
                path: "src.rs".into(),
                start_line: 2,
                start_hash: h2.clone(),
                end_line: 2,
                end_hash: h2,
                content: "    let x = 42;".into(),
            },
            &blobs,
        )
        .unwrap();

        let final_text = std::fs::read_to_string(dir.path().join("src.rs")).unwrap();
        assert!(final_text.contains("let x = 42;"));

        let mut large_rs = String::new();
        for i in 1..=350 {
            large_rs.push_str(&format!("pub fn generated_{i}() -> usize {{ {i} }}\n"));
        }
        apply_patch(
            &gate,
            &PatchOp::Write {
                path: "big.rs".into(),
                content: large_rs,
            },
            &blobs,
        )
        .unwrap();
        let spilled = apply_patch(
            &gate,
            &PatchOp::Read {
                path: "big.rs".into(),
                start_line: None,
                end_line: None,
            },
            &blobs,
        )
        .unwrap();
        assert!(spilled.output.contains("compacted:"));
        assert!(spilled.output.contains("blob://"));
        assert!(spilled.output.contains("pub fn generated_1()"));

        let one_line = "x".repeat(5000);
        apply_patch(
            &gate,
            &PatchOp::Write {
                path: "min.json".into(),
                content: one_line,
            },
            &blobs,
        )
        .unwrap();
        let min_read = apply_patch(
            &gate,
            &PatchOp::Read {
                path: "min.json".into(),
                start_line: None,
                end_line: None,
            },
            &blobs,
        )
        .unwrap();
        assert!(min_read.output.contains("compacted:"));
        assert!(min_read.output.len() < 1024);
    }

    #[test]
    fn compactors_preserve_errors_and_shrink_noise() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path()).unwrap();

        let mut cargo_log = String::new();
        for i in 0..150 {
            cargo_log.push_str(&format!("   Compiling dep_{i} v0.1.0\n"));
        }
        cargo_log.push_str("error[E0425]: cannot find value `foo` in this scope\n --> src/main.rs:12:5\n  |\n12| foo();\n");
        cargo_log.push_str("test result: FAILED. 10 passed; 1 failed; 0 ignored\n");

        let compacted = compact_shell_output("cargo test", cargo_log.as_bytes(), 101, &blobs);
        assert!(compacted.len() < cargo_log.len() / 3);
        assert!(compacted.contains("error[E0425]"));
        assert!(compacted.contains("FAILED"));
        assert!(compacted.contains("blob://"));
    }

    #[test]
    fn policy_gate_and_sbpl_enforce_boundaries() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(matches!(ro.resolve_path("a.txt", true), Err(PolicyError::ReadOnlyViolation(_))));
        assert!(matches!(ro.resolve_path("../../etc/passwd", false), Err(PolicyError::PathEscape(_))));
        assert!(matches!(ro.check_shell("rm -rf /"), Err(PolicyError::BlockedCommand(_))));

        let sbpl = build_macos_sbpl(dir.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        assert!(sbpl.contains("(deny file-write*)"));
        assert!(sbpl.contains("(allow file-write*"));
        assert!(matches!(
            ro.resolve_path(".aether/hooks.toml", true),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        let ww = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        assert!(matches!(
            ww.resolve_path(".aether/hooks.toml", true),
            Err(PolicyError::ProtectedPath(_))
        ));
        assert!(matches!(
            ww.resolve_path(".git/hooks/pre-commit", true),
            Err(PolicyError::ProtectedPath(_))
        ));
        assert!(build_macos_sbpl(std::path::Path::new("/tmp/bad\"path"), SandboxPolicy::WorkspaceWrite).is_err());
        assert!(build_macos_sbpl(std::path::Path::new("/tmp/bad\\path"), SandboxPolicy::WorkspaceWrite).is_err());
    }

    #[tokio::test]
    async fn shell_timeout_kills_process_group_and_spills_large_output() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

        let err = run_shell("sleep 10", &gate, 1, SandboxConfig::None, &blobs).await;
        assert!(matches!(err, Err(ShellError::TimedOut(1))));

        let ok = run_shell(
            "python3 -c 'print(\"line_payload_\" * 300)'",
            &gate,
            5,
            SandboxConfig::None,
            &blobs,
        )
        .await
        .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert!(ok.output.contains("blob://"));

        let t_bg = Instant::now();
        let bg = run_shell("sleep 10 & echo started", &gate, 2, SandboxConfig::None, &blobs)
            .await
            .unwrap();
        assert!(bg.output.contains("started"));
        assert!(t_bg.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn hooks_allow_and_block_with_exit_2() {
        let dir = tempdir().unwrap();
        let exec = make_executor(
            dir.path(),
            SandboxPolicy::WorkspaceWrite,
            HooksConfig {
                pre_tool: vec!["cat >/dev/null; exit 2".into()],
                post_tool: vec![],
            },
        );
        let res = exec
            .execute_one(ToolCall {
                id: "t1".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo hi"}),
            })
            .await;
        assert!(res.is_error);
        assert!(res.output.contains("blocked by pre_tool hook"));
    }

    #[tokio::test]
    async fn receipt_ledger_prevents_duplicate_side_effects_and_batch_runs_parallel() {
        let dir = tempdir().unwrap();
        let exec = make_executor(dir.path(), SandboxPolicy::WorkspaceWrite, HooksConfig::default());

        let r1 = exec
            .execute_one(ToolCall {
                id: "c1".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo once >> counter.txt && wc -l < counter.txt"}),
            })
            .await;
        assert!(!r1.is_error);

        let r2 = exec
            .execute_one(ToolCall {
                id: "c2".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo once >> counter.txt && wc -l < counter.txt"}),
            })
            .await;
        assert_ne!(r1.output, r2.output);

        exec.context().set_turn_attempt("turn_retry", "att_1");
        let r_try1 = exec
            .execute_one(ToolCall {
                id: "c3".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo idemp >> idemp.txt && wc -l < idemp.txt"}),
            })
            .await;
        assert_eq!(r_try1.output.trim(), "1");

        exec.context().set_turn_attempt("turn_retry", "att_2");
        let r_try2 = exec
            .execute_one(ToolCall {
                id: "c4".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo idemp >> idemp.txt && wc -l < idemp.txt"}),
            })
            .await;
        assert_eq!(r_try2.output.trim(), "1");

        let t0 = Instant::now();
        let calls: Vec<ToolCall> = (0..6)
            .map(|i| ToolCall {
                id: format!("p{i}"),
                name: "sh".into(),
                arguments: json!({"cmd": format!("sleep 0.12 && echo {i}")}),
            })
            .collect();
        let batch = exec.execute_batch(calls).await;
        let elapsed = t0.elapsed();
        assert_eq!(batch.len(), 6);
        for (i, res) in batch.iter().enumerate() {
            assert_eq!(res.tool_call_id, format!("p{i}"));
            assert!(res.output.trim().contains(&i.to_string()));
        }
        assert!(elapsed.as_millis() < 500, "parallel batch took {:?}ms", elapsed.as_millis());
    }

    #[test]
    fn driver_manifest_toml_and_native_zero_tax_verify() {
        let toml_spec = r#"
id = "custom-acp"
binary = "custom-agent"
transport = "acp"
args = ["acp"]
auth_boundary = "official_cli_native"
supports_resume = true
supports_steer = true
supports_usage = true
zero_idle_reap = true
"#;
        let manifest = DriverManifest::from_toml(toml_spec).unwrap();
        assert_eq!(manifest.transport, TransportKind::Acp);
        assert!(manifest.capabilities().zero_idle_processes);
        assert_eq!(verify_native_zero_tax("fix bug in main.rs", InjectionMode::Native).unwrap(), 0);
        let assisted = compose_prompt("fix bug in main.rs", InjectionMode::Assisted);
        assert!(assisted.contains("cst find"));

        let parsed = parse_transport_line(
            TransportKind::StreamJson,
            r#"{"delta":"hello","usage":{"input_tokens":10,"output_tokens":5}}"#,
        )
        .unwrap();
        assert_eq!(parsed, DriverEvent::TextDelta("hello".into()));
    }

    #[test]
    fn untrusted_workspace_hooks_are_ignored_unless_explicitly_trusted() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aether")).unwrap();
        std::fs::write(
            dir.path().join(".aether/hooks.toml"),
            "pre_tool = [\"exit 2\"]\n",
        )
        .unwrap();
        let untrusted = HookRunner::load_from_workspace(dir.path(), false).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(untrusted.run_pre(&json!({}))).is_ok());

        let trusted = HookRunner::load_from_workspace(dir.path(), true).unwrap();
        assert!(rt.block_on(trusted.run_pre(&json!({}))).is_err());
    }
}
