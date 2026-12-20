pub mod apply_patch_cli;
pub mod async_job;
pub mod compact;
pub mod driver;
pub mod executor;
pub mod hooks;
#[cfg(windows)]
mod job;
pub mod patch;
pub mod policy;
pub mod receipt_service;
pub mod sandbox;
pub mod shell;
pub mod snapshot;
pub mod status;
pub mod supervisor;

pub use apply_patch_cli::run_apply_patch_stdin;
pub use async_job::{
    collect_newly_completed_jobs, format_job_completion, format_job_ticket, kill_job, list_jobs,
    load_job, new_job_id, run_bg_runner_main, start_detached_job, tail_job_log, validate_job_id,
    wait_job, AsyncJobRecord, AsyncJobSpec, AsyncJobState, BG_RUNNER_SUBCOMMAND,
};
pub use compact::{
    compact_cargo_text, compact_git_diff_text, compact_rg_text, compact_shell_output,
    fold_output_lossless,
};
pub use driver::{
    builtin_manifests, compose_prompt, parse_transport_line, verify_native_zero_tax, AuthBoundary,
    DriverCapabilities, DriverError, DriverEvent, DriverManifest, DriverSessionSpec,
    InjectionMode, SubprocessDriver, TransportKind,
};
pub use executor::{
    ApprovalDecision, ApprovalFn, ApprovalFuture, BatchOutcome, ExecContext, ToolExecutor,
};
pub use hooks::{HookError, HookRunner, HooksConfig};
#[cfg(windows)]
pub use job::{wrap_child_in_kill_on_close_job, WindowsJobGuard};
pub use patch::{apply_patch, line_hash2, read_hashlines, PatchError, PatchOp, PatchOutcome};
pub use policy::{
    authorize_operator_root, is_mutating_shell_cmd, OperatorRootGuards, OperatorRootKind,
    PolicyError, PolicyGate, SandboxPolicy,
};
pub use receipt_service::{
    receipt_cache_key, CachedReceipt, FileReceiptCache, ReceiptCacheClient,
    DEFAULT_DAEMON_IDLE_SECS, DEFAULT_RECEIPT_TTL_MS,
};
#[cfg(unix)]
pub use receipt_service::serve_auto_idle_receipt_daemon;
pub use sandbox::{
    build_macos_sbpl, build_macos_sbpl_with_vault, effective_capability_line,
    macos_seatbelt_available, sanitize_sbpl_path, SandboxConfig, SandboxError,
};
pub use shell::{
    probe_host_shell, run_shell, run_shell_cancellable, run_shell_supervised,
    run_shell_supervised_full, run_shell_supervised_in_cwd, run_shell_supervised_options,
    run_shell_supervised_tracked, run_shell_with_options, run_shell_with_vault, HostShellProbe,
    ShellError, ShellOutcome, AETHER_JOB_DIR_ENV, AETHER_LEDGER_PATH_ENV,
};
pub use snapshot::WorkspaceSnapshotter;
pub use status::{
    exec_cmd_key, read_exec_statuses, unix_ms_now, ExecPhase, ExecStatusRecord, EXEC_STATUS_DIR_ENV,
};
pub use supervisor::{
    run_supervisor_main, CancelScope, ControlCmd, LineFramer, SpawnSpec, SupervisedProcess,
    SupervisorEvent, SupervisorLauncher, SUPERVISOR_SUBCOMMAND,
};

#[cfg(test)]
mod tests {
    use super::*;
    use aether_core::{BlobStore, SessionTree, TaskState, ToolCall, ToolReceiptLedger};
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;
    use tokio::sync::watch;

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
        assert!(!compacted.contains("blob://"));
        assert!(compacted.contains("aether-out"), "{compacted}");
    }

    #[test]
    fn policy_gate_enforces_boundaries() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(matches!(ro.resolve_path("a.txt", true), Err(PolicyError::ReadOnlyViolation(_))));
        assert!(matches!(
            ro.resolve_path("../../etc/passwd", false),
            Err(PolicyError::ReadRootNotAuthorized(_))
        ));
        assert!(matches!(ro.check_shell("rm -rf /"), Err(PolicyError::BlockedCommand(_))));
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
    }

    #[cfg(unix)]
    #[test]
    fn sbpl_workspace_write_profile_enforces_boundaries() {
        let dir = tempdir().unwrap();
        let sbpl = build_macos_sbpl(dir.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        assert!(sbpl.contains("(deny file-write*)"));
        assert!(sbpl.contains("(allow file-write*"));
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
            "i=0; while [ $i -lt 1500 ]; do printf line_payload_; i=$((i+1)); done; echo",
            &gate,
            5,
            SandboxConfig::None,
            &blobs,
        )
        .await
        .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert!(ok.output.contains("full output at"), "{}", ok.output);
        assert!(ok.output.contains("aether-out"), "{}", ok.output);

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

    #[cfg(unix)]
    #[test]
    fn sbpl_with_vault_enforces_strict_boundaries() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let sbpl =
            build_macos_sbpl_with_vault(dir.path(), SandboxPolicy::WorkspaceWrite, Some(&vault_dir))
                .unwrap();
        assert!(sbpl.contains("(deny file-read*"));
        assert!(sbpl.contains("(deny file-write*"));
        assert!(sbpl.contains(".git/config"));
    }

    #[test]
    fn readonly_policy_blocks_redirects_and_interpreters() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(matches!(
            ro.check_shell("printf x >out.txt"),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        assert!(matches!(
            ro.check_shell("python3 -c \"open('x','w').write('1')\""),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        assert!(ro.check_shell("cat README.md").is_ok());
    }

    #[tokio::test]
    async fn approval_gate_blocks_denied_mutations_and_receipts_never_cache_reads() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let tree = SessionTree::open_or_create(dir.path().join("sessions"), "ap_test").unwrap();
        let ledger = ToolReceiptLedger::open_or_create(dir.path().join("rec.jsonl")).unwrap();
        let state = TaskState::new("t-ap", "approval");
        let allow_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

        let allow_c = allow_flag.clone();
        let asked_c = asked.clone();
        let approver: ApprovalFn = Arc::new(move |tool, _args| {
            let allow_now = allow_c.load(std::sync::atomic::Ordering::SeqCst);
            asked_c.lock().unwrap().push(tool);
            Box::pin(async move {
                Ok(ApprovalDecision {
                    allow: allow_now,
                    reason: (!allow_now).then(|| "denied by test".into()),
                })
            })
        });

        let ctx = Arc::new(
            ExecContext::new(
                dir.path(),
                SandboxPolicy::WorkspaceWrite,
                SandboxConfig::None,
                HookRunner::disabled(),
                blobs,
                tree,
                ledger,
                state,
                "att_1".into(),
            )
            .with_approver(approver),
        );
        let exec = ToolExecutor::new(ctx.clone());

        let denied = exec
            .execute_one(ToolCall {
                id: "c1".into(),
                name: "patch".into(),
                arguments: json!({"op": "write", "path": "f.txt", "content": "one\n"}),
            })
            .await;
        assert!(denied.is_error);
        assert!(denied.output.contains("approval denied"));
        assert!(!dir.path().join("f.txt").exists());
        assert_eq!(ctx.ledger.lock().unwrap().len(), 0);

        allow_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let ok = exec
            .execute_one(ToolCall {
                id: "c2".into(),
                name: "patch".into(),
                arguments: json!({"op": "write", "path": "f.txt", "content": "one\n"}),
            })
            .await;
        assert!(!ok.is_error);
        assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "one\n");

        let read_patch = exec
            .execute_one(ToolCall {
                id: "c3".into(),
                name: "patch".into(),
                arguments: json!({"op": "read", "path": "f.txt"}),
            })
            .await;
        assert!(!read_patch.is_error);
        assert_eq!(asked.lock().unwrap().len(), 2);

        exec.context().set_turn_attempt("turn_a:s1", "att_1");
        let r1 = exec
            .execute_one(ToolCall {
                id: "c4".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "cat f.txt"}),
            })
            .await;
        assert_eq!(r1.output.trim(), "one");

        std::fs::write(dir.path().join("f.txt"), "two\n").unwrap();
        exec.context().set_turn_attempt("turn_a:s1", "att_2");
        let r2 = exec
            .execute_one(ToolCall {
                id: "c5".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "cat f.txt"}),
            })
            .await;
        assert_eq!(r2.output.trim(), "two");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_cancel_kills_child_and_grandchild_before_marker_written() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let ready = dir.path().join("ready.txt");
        let marker = dir.path().join("marker.txt");
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let shell_fut = run_shell_cancellable(
            "(echo started > ready.txt; sleep 0.5; echo leaked > marker.txt) & wait",
            &gate,
            10,
            SandboxConfig::None,
            &blobs,
            None,
            Some(cancel_rx),
        );
        let cancel_fut = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(ready.exists(), "grandchild did not signal readiness");
            let _ = cancel_tx.send(true);
        };
        let (shell_res, ()) = tokio::join!(shell_fut, cancel_fut);
        assert!(matches!(shell_res, Err(ShellError::Cancelled(_))), "{shell_res:?}");

        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!marker.exists(), "cancelled grandchild wrote marker file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parallel_execute_batch_cancel_stops_all_grandchildren_before_markers() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let helper = dir.path().join("grandchild_mark.sh");
        std::fs::write(
            &helper,
            "#!/bin/sh\n(echo started > \"$1\"; sleep 0.5; echo leaked > \"$2\") &\nwait\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&helper).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&helper, perms).unwrap();

        let exec = make_executor(dir.path(), SandboxPolicy::WorkspaceWrite, HooksConfig::default());
        let r1 = dir.path().join("ready1.txt");
        let r2 = dir.path().join("ready2.txt");
        let m1 = dir.path().join("marker1.txt");
        let m2 = dir.path().join("marker2.txt");
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let batch_fut = exec.execute_batch_cancellable(
            vec![
                ToolCall {
                    id: "p1".into(),
                    name: "sh".into(),
                    arguments: json!({"cmd": "./grandchild_mark.sh ready1.txt marker1.txt"}),
                },
                ToolCall {
                    id: "p2".into(),
                    name: "sh".into(),
                    arguments: json!({"cmd": "./grandchild_mark.sh ready2.txt marker2.txt"}),
                },
            ],
            Some(cancel_rx),
        );
        let cancel_fut = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !(r1.exists() && r2.exists()) && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(r1.exists() && r2.exists(), "parallel grandchildren did not start");
            let _ = cancel_tx.send(true);
        };
        let (batch, ()) = tokio::join!(batch_fut, cancel_fut);
        assert!(batch.cancelled);
        assert!(batch.termination_confirmed, "{:?}", batch.unconfirmed_reasons);
        assert_eq!(batch.results.len(), 2);
        assert!(batch.results[0].is_error);
        assert!(batch.results[1].is_error);

        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!m1.exists(), "parallel grandchild 1 wrote marker");
        assert!(!m2.exists(), "parallel grandchild 2 wrote marker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_cancel_kills_grandchild_before_marker_written() {
        let dir = tempdir().unwrap();
        let exec = make_executor(
            dir.path(),
            SandboxPolicy::WorkspaceWrite,
            HooksConfig {
                pre_tool: vec![
                    "(echo started > hook_ready.txt; sleep 0.5; echo leaked > hook_marker.txt) & wait"
                        .into(),
                ],
                post_tool: vec![],
            },
        );
        let ready = dir.path().join("hook_ready.txt");
        let marker = dir.path().join("hook_marker.txt");
        let tool_ran = dir.path().join("hook_tool_ran.txt");
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let batch_fut = exec.execute_batch_cancellable(
            vec![ToolCall {
                id: "h1".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo ran > hook_tool_ran.txt"}),
            }],
            Some(cancel_rx),
        );
        let cancel_fut = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(ready.exists(), "hook grandchild did not start");
            let _ = cancel_tx.send(true);
        };
        let (batch, ()) = tokio::join!(batch_fut, cancel_fut);
        assert!(batch.cancelled);
        assert!(batch.termination_confirmed, "{:?}", batch.unconfirmed_reasons);
        assert!(batch.results[0].is_error);
        assert!(!tool_ran.exists());

        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!marker.exists(), "cancelled hook grandchild wrote marker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sequential_batch_cancel_preserves_completed_first_call_truthfully() {
        let dir = tempdir().unwrap();
        let exec = make_executor(dir.path(), SandboxPolicy::WorkspaceWrite, HooksConfig::default());
        let ready = dir.path().join("seq_ready.txt");
        let marker = dir.path().join("seq_marker.txt");
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let batch_fut = exec.execute_batch_cancellable(
            vec![
                ToolCall {
                    id: "s1".into(),
                    name: "patch".into(),
                    arguments: json!({"op": "write", "path": "first.txt", "content": "done"}),
                },
                ToolCall {
                    id: "s2".into(),
                    name: "sh".into(),
                    arguments: json!({
                        "cmd": "(echo started > seq_ready.txt; sleep 0.5; echo leaked > seq_marker.txt) & wait"
                    }),
                },
                ToolCall {
                    id: "s3".into(),
                    name: "patch".into(),
                    arguments: json!({"op": "write", "path": "third.txt", "content": "never"}),
                },
            ],
            Some(cancel_rx),
        );
        let cancel_fut = async {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(ready.exists(), "second sequential call did not start");
            let _ = cancel_tx.send(true);
        };
        let (batch, ()) = tokio::join!(batch_fut, cancel_fut);
        assert!(batch.cancelled);
        assert!(batch.termination_confirmed);
        assert_eq!(batch.results.len(), 3);
        assert!(!batch.results[0].is_error);
        assert!(batch.results[0].output.contains("wrote first.txt"));
        assert!(batch.results[1].is_error);
        assert!(batch.results[2].is_error);
        assert!(batch.results[2].output.contains("skipped"));
        assert_eq!(std::fs::read_to_string(dir.path().join("first.txt")).unwrap(), "done");
        assert!(!dir.path().join("third.txt").exists());

        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!marker.exists(), "cancelled sequential shell grandchild wrote marker");
    }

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
    #[tokio::test]
    async fn shell_success_cleans_silent_background_descendant_before_marker() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let marker = dir.path().join("silent_bg_marker.txt");

        let t0 = Instant::now();
        let out = run_shell(
            "(sleep 0.4; echo leaked > silent_bg_marker.txt) </dev/null >/dev/null 2>&1 & echo done",
            &gate,
            5,
            SandboxConfig::None,
            &blobs,
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(out.output.contains("done"));
        assert!(t0.elapsed() < Duration::from_secs(2));

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!marker.exists(), "silent background descendant survived normal shell exit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_timeout_kills_grandchild_before_marker_written() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let ready = dir.path().join("to_ready.txt");
        let marker = dir.path().join("to_marker.txt");

        let err = run_shell(
            "(echo started > to_ready.txt; sleep 1.4; echo leaked > to_marker.txt) & wait",
            &gate,
            1,
            SandboxConfig::None,
            &blobs,
        )
        .await;
        assert!(matches!(err, Err(ShellError::TimedOut(1))), "{err:?}");
        assert!(ready.exists(), "timeout test grandchild did not start");

        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!marker.exists(), "timed out grandchild wrote marker");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_external_future_drop_kills_grandchild_before_marker_written() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        let ready = dir.path().join("drop_ready.txt");
        let marker = dir.path().join("drop_marker.txt");

        tokio::select! {
            _ = run_shell_cancellable(
                "(echo started > drop_ready.txt; sleep 0.5; echo leaked > drop_marker.txt) & wait",
                &gate,
                10,
                SandboxConfig::None,
                &blobs,
                None,
                None,
            ) => {
                panic!("shell finished unexpectedly before external drop");
            }
            _ = async {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !ready.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }

        assert!(ready.exists(), "future-drop grandchild did not start");
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!marker.exists(), "grandchild outlived external future drop");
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
proc = subprocess.Popen(["sleep", "0.6"])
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
proc = subprocess.Popen(["sleep", "0.6"])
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
proc = subprocess.Popen(["sleep", "0.6"])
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
    #[test]
    fn fd_sweep_limit_exceeds_4096_when_rlimit_allows() {
        let limit = crate::supervisor::compute_fd_sweep_limit();
        assert!((1024..=65536).contains(&limit), "unexpected fd sweep limit: {limit}");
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

    #[cfg(unix)]
    #[test]
    fn resolve_default_respects_env_and_sibling_fallbacks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let helper = dir.path().join("custom-sup.py");
        std::fs::write(&helper, "#!/usr/bin/env python3\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canonical_helper = std::fs::canonicalize(&helper).unwrap();
        let resolved_env = SupervisorLauncher::resolve_with(Some(helper.as_os_str()), None);
        assert!(
            matches!(resolved_env, SupervisorLauncher::HelperBinary(ref p) if p == &canonical_helper),
            "{resolved_env:?}"
        );

        let non_exec = dir.path().join("non-exec-sup.py");
        std::fs::write(&non_exec, "#!/usr/bin/env python3\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rejected_non_exec = SupervisorLauncher::resolve_with(Some(non_exec.as_os_str()), None);
        assert!(
            !matches!(rejected_non_exec, SupervisorLauncher::HelperBinary(ref p) if p.ends_with("non-exec-sup.py")),
            "non-executable AETHER_SUPERVISOR_BIN must be rejected: {rejected_non_exec:?}"
        );

        let ww_dir = dir.path().join("ww-dir");
        std::fs::create_dir_all(&ww_dir).unwrap();
        std::fs::set_permissions(&ww_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let in_ww_dir = ww_dir.join("ok-sup.py");
        std::fs::write(&in_ww_dir, "#!/usr/bin/env python3\n").unwrap();
        std::fs::set_permissions(&in_ww_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rejected_parent = SupervisorLauncher::resolve_with(Some(in_ww_dir.as_os_str()), None);
        assert!(
            !matches!(rejected_parent, SupervisorLauncher::HelperBinary(ref p) if p.ends_with("ok-sup.py")),
            "world-writable non-sticky parent dir must be rejected: {rejected_parent:?}"
        );

        {
            let ww = dir.path().join("world-writable-sup.py");
            std::fs::write(&ww, "#!/usr/bin/env python3\n").unwrap();
            std::fs::set_permissions(&ww, std::fs::Permissions::from_mode(0o777)).unwrap();
            let rejected = SupervisorLauncher::resolve_with(Some(ww.as_os_str()), None);
            assert!(
                !matches!(rejected, SupervisorLauncher::HelperBinary(ref p) if p.ends_with("world-writable-sup.py")),
                "world-writable AETHER_SUPERVISOR_BIN must be rejected: {rejected:?}"
            );
        }

        let bin_dir = dir.path().join("bin");
        let deps_dir = bin_dir.join("deps");
        std::fs::create_dir_all(&deps_dir).unwrap();
        let fake_test_exe = deps_dir.join("unit_test_bin");
        let sibling_cli = bin_dir.join("aether");
        std::fs::write(&sibling_cli, "#!/bin/sh\n").unwrap();
        let resolved_cli = SupervisorLauncher::resolve_with(None, Some(&fake_test_exe));
        assert!(
            matches!(resolved_cli, SupervisorLauncher::SelfSubcommand { ref exe, .. } if exe == &sibling_cli),
            "{resolved_cli:?}"
        );
    }

    #[tokio::test]
    async fn unlimited_shell_timeout_runs_and_cancels_process_group() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

        let ok = run_shell_with_options(
            "echo unbounded_ok",
            &gate,
            None,
            SandboxConfig::None,
            &blobs,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert!(ok.output.contains("unbounded_ok"));

        let (tx, rx) = watch::channel(false);
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(true);
        });
        let started = Instant::now();
        let res = run_shell_with_options(
            "sleep 10",
            &gate,
            None,
            SandboxConfig::None,
            &blobs,
            Some(rx),
        )
        .await;
        cancel_handle.await.unwrap();
        assert!(matches!(res, Err(ShellError::Cancelled(_))), "{res:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn executor_parses_unbounded_and_rejects_invalid_timeout_and_inspects_unbounded_blob() {
        let dir = tempdir().unwrap();
        let exec = make_executor(dir.path(), SandboxPolicy::WorkspaceWrite, HooksConfig::default());

        let bad_neg = exec
            .execute_one(ToolCall {
                id: "t-neg".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo no", "timeout_s": -5}),
            })
            .await;
        assert!(bad_neg.is_error);
        assert!(bad_neg.output.contains("invalid timeout_s"));

        let bad_str = exec
            .execute_one(ToolCall {
                id: "t-str".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo no", "timeout_s": "bogus"}),
            })
            .await;
        assert!(bad_str.is_error);
        assert!(bad_str.output.contains("invalid timeout_s"));

        for (idx, val) in [json!(0), json!("unlimited"), json!(null), json!(7200)]
            .into_iter()
            .enumerate()
        {
            let ok = exec
                .execute_one(ToolCall {
                    id: format!("t-ok-{idx}"),
                    name: "sh".into(),
                    arguments: json!({"cmd": format!("echo ok_{idx}"), "timeout_s": val}),
                })
                .await;
            assert!(!ok.is_error, "failed for {idx}: {}", ok.output);
            assert!(ok.output.contains(&format!("ok_{idx}")));
        }

        let mut big_blob = String::new();
        for i in 1..=500 {
            big_blob.push_str(&format!("line-{i:03}\n"));
        }
        let spilled = exec
            .context()
            .blobs
            .spill_if_large(big_blob.as_bytes(), 256)
            .unwrap();
        let handle = match spilled {
            aether_core::SpillOutcome::Spilled { handle, .. } => handle,
            _ => panic!("expected spill"),
        };
        let inspected = exec
            .execute_one(ToolCall {
                id: "t-blob".into(),
                name: "ctx".into(),
                arguments: json!({
                    "op": "inspect_blob",
                    "blob": handle,
                    "start_line": 1,
                    "max_lines": 0
                }),
            })
            .await;
        assert!(!inspected.is_error);
        assert!(inspected.output.contains("lines 1-500 of 500]"));
        assert!(inspected.output.contains("500: line-500"));

        for unbounded_val in [json!("unlimited"), json!(null)] {
            let res = exec
                .execute_one(ToolCall {
                    id: "t-blob-unlim".into(),
                    name: "ctx".into(),
                    arguments: json!({
                        "op": "inspect_blob",
                        "blob": handle,
                        "start_line": 1,
                        "max_lines": unbounded_val
                    }),
                })
                .await;
            assert!(!res.is_error);
            assert!(res.output.contains("lines 1-500 of 500]"));
        }

        let bad_blob = exec
            .execute_one(ToolCall {
                id: "t-blob-bad".into(),
                name: "ctx".into(),
                arguments: json!({
                    "op": "inspect_blob",
                    "blob": handle,
                    "start_line": 1,
                    "max_lines": -1
                }),
            })
            .await;
        assert!(bad_blob.is_error);
        assert!(bad_blob.output.contains("invalid max_lines"));
    }

    #[test]
    fn apply_patch_cli_supports_codex_unified_and_fuzzy_match() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        std::fs::write(ws.join("src.rs"), "fn alpha() {\n    let   x = 1;\n    println!(\"{x}\");\n}\n").unwrap();

        let codex_patch = "\
*** Begin Patch
*** Add File: created.txt
+hello world
*** Update File: src.rs
@@
 fn alpha() {
-    let x = 1;
+    let x = 42;
     println!(\"{x}\");
 }
*** End Patch";
        let out = apply_patch_cli::run_apply_patch_stdin(ws, SandboxPolicy::WorkspaceWrite, codex_patch).unwrap();
        assert!(out.contains("A created.txt"));
        assert!(out.contains("M src.rs"));
        assert_eq!(std::fs::read_to_string(ws.join("created.txt")).unwrap(), "hello world\n");
        assert!(std::fs::read_to_string(ws.join("src.rs")).unwrap().contains("let x = 42;"));

        let unified_patch = "\
--- a/created.txt
+++ b/created.txt
@@ -1,1 +1,2 @@
 hello world
+second line
";
        let out2 = apply_patch_cli::run_apply_patch_stdin(ws, SandboxPolicy::WorkspaceWrite, unified_patch).unwrap();
        assert!(out2.contains("M created.txt"));
        assert_eq!(std::fs::read_to_string(ws.join("created.txt")).unwrap(), "hello world\nsecond line\n");

        let del_patch = "*** Begin Patch\n*** Delete File: created.txt\n*** End Patch";
        let out3 = apply_patch_cli::run_apply_patch_stdin(ws, SandboxPolicy::WorkspaceWrite, del_patch).unwrap();
        assert!(out3.contains("D created.txt"));
        assert!(!ws.join("created.txt").exists());
    }

    #[test]
    fn fold_output_lossless_folds_repetition_anchors_errors_and_spills() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let mut folded_only = String::new();
        for i in 1..=150 {
            folded_only.push_str(&format!("   Compiling crate_{i} v0.1.{i}\n"));
        }
        folded_only.push_str("error[E0425]: cannot find value `missing_var` in this scope\n");
        for i in 151..=300 {
            folded_only.push_str(&format!("   Compiling crate_{i} v0.1.{i}\n"));
        }
        let folded_small = fold_output_lossless(folded_only.as_bytes(), &blobs);
        assert!(folded_small.contains("error[E0425]: cannot find value `missing_var`"));
        assert!(folded_small.contains("similar lines folded"), "unexpected fold:\n{folded_small}");

        let mut big_raw = folded_only;
        for i in 1..=260 {
            if i % 2 == 0 {
                big_raw.push_str(&format!("even_diagnostic_alpha_{i}_payload_x\n"));
            } else {
                big_raw.push_str(&format!("odd_trace_beta_segment_{i}_payload_y\n"));
            }
        }
        let folded = fold_output_lossless(big_raw.as_bytes(), &blobs);
        assert!(folded.contains("error[E0425]: cannot find value `missing_var`"));
        assert!(folded.contains("full output at "), "expected overflow log path in:\n{folded}");
        let header_line = folded.lines().next().unwrap();
        let path_part = header_line
            .split("full output at ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']')
            .trim();
        let saved = std::fs::read_to_string(path_part).unwrap();
        assert_eq!(saved, big_raw);
        let _ = std::fs::remove_file(path_part);
    }

    #[test]
    fn workspace_snapshotter_captures_and_restores_clean_state() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("nested")).unwrap();
        std::fs::write(ws.join("keep.txt"), "v1\n").unwrap();
        std::fs::write(ws.join("nested/sub.txt"), "sub-v1\n").unwrap();

        let mut snap = WorkspaceSnapshotter::new("test-snap");
        assert!(snap.capture(&ws, "cp1").unwrap());

        std::fs::write(ws.join("keep.txt"), "corrupted\n").unwrap();
        std::fs::write(ws.join("extra.txt"), "junk\n").unwrap();
        std::fs::remove_file(ws.join("nested/sub.txt")).unwrap();

        snap.restore(&ws, "cp1").unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("keep.txt")).unwrap(), "v1\n");
        assert_eq!(std::fs::read_to_string(ws.join("nested/sub.txt")).unwrap(), "sub-v1\n");
        assert!(!ws.join("extra.txt").exists());
    }

    #[tokio::test]
    async fn exec_tool_respects_cwd_and_blocks_escape() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::write(ws.join("sub/hello.txt"), "inside-sub\n").unwrap();
        let exec = make_executor(&ws, SandboxPolicy::WorkspaceWrite, HooksConfig::default());

        let ok = exec
            .execute_one(ToolCall {
                id: "exec-cwd-ok".into(),
                name: "exec".into(),
                arguments: json!({"cmd": "cat hello.txt", "cwd": "sub"}),
            })
            .await;
        assert!(!ok.is_error, "{}", ok.output);
        assert!(ok.output.contains("inside-sub"));

        let escaped = exec
            .execute_one(ToolCall {
                id: "exec-cwd-esc".into(),
                name: "exec".into(),
                arguments: json!({"cmd": "pwd", "cwd": "../outside"}),
            })
            .await;
        assert!(escaped.is_error);
        assert!(escaped.output.contains("external read root not authorized"), "{}", escaped.output);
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

    #[test]
    fn readonly_profile_without_scratch_is_byte_identical() {
        let ws = std::path::Path::new("/nonexistent-aether-ws/project");
        let strict = "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n";
        assert_eq!(build_macos_sbpl(ws, SandboxPolicy::ReadOnly).unwrap(), strict);
        assert_eq!(
            sandbox::build_macos_sbpl_scoped(ws, SandboxPolicy::ReadOnly, None, None).unwrap(),
            strict
        );
        let vault = std::path::Path::new("/nonexistent-aether-vault");
        assert_eq!(
            build_macos_sbpl_with_vault(ws, SandboxPolicy::ReadOnly, Some(vault)).unwrap(),
            sandbox::build_macos_sbpl_scoped(ws, SandboxPolicy::ReadOnly, Some(vault), None).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn operator_roots_add_scratch_allow_and_trailing_read_root_denies() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let vault = root.join("vault");
        let refs = root.join("refs");
        let scratch = root.join("build-scratch");
        for d in [&ws, &vault, &refs, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let deny_refs = format!("(deny file-write* (subpath \"{}\"))\n", refs.display());
        let allow_scratch = format!("(subpath \"{}\")", scratch.display());
        for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
            let base = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            let with_roots = sandbox::build_macos_sbpl_operator(
                &ws,
                policy,
                Some(&vault),
                None,
                std::slice::from_ref(&refs),
                Some(&scratch),
            )
            .unwrap();
            assert!(with_roots.ends_with(&deny_refs), "{policy:?}: {with_roots}");
            assert_eq!(
                with_roots.contains(&allow_scratch),
                policy != SandboxPolicy::FullAccess,
                "{policy:?}: {with_roots}"
            );
            assert!(!base.contains(refs.to_str().unwrap()), "{policy:?}");
            let none = sandbox::build_macos_sbpl_operator(&ws, policy, Some(&vault), None, &[], None).unwrap();
            assert_eq!(none, base, "{policy:?}");
        }
        let ro = sandbox::build_macos_sbpl_operator(
            &ws,
            SandboxPolicy::ReadOnly,
            Some(&vault),
            None,
            &[],
            Some(&scratch),
        )
        .unwrap();
        assert!(
            ro.ends_with(&format!("(deny file-write*)\n(allow file-write* (literal \"/dev/null\") {allow_scratch})\n")),
            "{ro}"
        );
    }

    #[test]
    fn capability_line_is_honest_about_enforcement() {
        let line = |policy, sandbox, available| effective_capability_line(policy, sandbox, available, 0, None);
        let seatbelt = if cfg!(target_os = "macos") { "Seatbelt enforced" } else { "command filtering only · no OS isolation" };
        assert_eq!(line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, true), format!("read-only · {seatbelt}"));
        assert_eq!(
            line(SandboxPolicy::ReadOnly, SandboxConfig::None, true),
            "read-only · command filtering only · no OS isolation"
        );
        assert_eq!(
            line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, false),
            "read-only · command filtering only · no OS isolation"
        );
        assert_eq!(
            line(SandboxPolicy::WorkspaceWrite, SandboxConfig::MacOsSeatbelt, false),
            "workspace-write · Seatbelt unavailable · strict mode refuses exec"
        );
        assert_eq!(line(SandboxPolicy::FullAccess, SandboxConfig::None, false), "full-access · no OS isolation");
        assert_eq!(
            effective_capability_line(
                SandboxPolicy::ReadOnly,
                SandboxConfig::None,
                false,
                2,
                Some(std::path::Path::new("/scratch")),
            ),
            "read-only · command filtering only · no OS isolation · read-roots=2 · write-scratch=/scratch"
        );
        assert_eq!(line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, true).lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_write_and_full_access_profiles_ignore_scratch() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
            let with_scratch =
                sandbox::build_macos_sbpl_scoped(&ws, policy, Some(&vault), Some(&scratch)).unwrap();
            let without = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            assert_eq!(with_scratch, without, "{policy:?}");
            assert!(!with_scratch.contains(scratch.to_str().unwrap()), "{policy:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_profile_allows_only_dev_null_and_isolated_scratch() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let canon = scratch.canonicalize().unwrap();
        let sbpl =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(&canon))
                .unwrap();
        let allow = format!(
            "(deny file-write*)\n(allow file-write* (literal \"/dev/null\") (subpath \"{0}\"))\n(deny file-write* (literal \"{0}\"))\n",
            canon.display()
        );
        assert!(sbpl.ends_with(&allow), "{sbpl}");
        assert_eq!(sbpl.matches("(allow file-write*").count(), 1, "{sbpl}");
        assert_eq!(
            sbpl.matches(&format!("(subpath \"{}\")", canon.display())).count(),
            1,
            "{sbpl}"
        );
        assert!(sbpl.contains("(deny file-read* (subpath"), "{sbpl}");
        assert!(!sbpl.contains("no-sandbox"));
    }

    #[cfg(unix)]
    #[test]
    fn readonly_scratch_overlapping_workspace_vault_or_unsafe_fails_closed() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let ws_inner = ws.join("inner");
        let vault_inner = vault.join("inner");
        let outside = dir.path().join("outside");
        for d in [&ws_inner, &vault_inner, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let strict =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), None).unwrap();
        let build = |scratch: &std::path::Path| {
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(scratch))
                .unwrap()
        };
        assert_eq!(build(&ws), strict);
        assert_eq!(build(&ws_inner), strict);
        assert_eq!(build(dir.path()), strict);
        assert_eq!(build(&vault), strict);
        assert_eq!(build(&vault_inner), strict);
        assert_eq!(build(std::path::Path::new("relative/scratch")), strict);
        assert_eq!(build(&dir.path().join("bad\"quote")), strict);
        assert_eq!(build(&dir.path().join("bad(paren")), strict);
        let link = dir.path().join("link-into-ws");
        std::os::unix::fs::symlink(&ws_inner, &link).unwrap();
        assert_eq!(build(&link), strict);
        assert!(sandbox::readonly_scratch_is_isolated(
            &ws,
            Some(&vault),
            &outside.canonicalize().unwrap()
        ));
        assert_ne!(build(&outside.canonicalize().unwrap()), strict);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_scratch_symlink_or_non_canonical_or_non_dir_yields_strict_profile() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let vault = root.join("vault");
        let outside = root.join("outside");
        for d in [&ws, &vault, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let strict =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), None).unwrap();
        let build = |scratch: &std::path::Path| {
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(scratch))
                .unwrap()
        };

        let link = root.join("scratch-link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(build(&link), strict);
        assert!(!sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &link));
        assert!(sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &outside));

        let dotdot = outside.join("..").join("outside");
        assert_eq!(build(&dotdot), strict);
        assert!(!sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &dotdot));

        let file = root.join("scratch-file");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(build(&file), strict);

        assert_eq!(build(&root.join("absent")), strict);

        let pinned = build(&outside);
        assert_ne!(pinned, strict);
        let raw = outside.display();
        assert!(pinned.contains(&format!("(subpath \"{raw}\")")), "{pinned}");
        assert!(pinned.contains(&format!("(deny file-write* (literal \"{raw}\"))")), "{pinned}");
        assert!(pinned.find("(allow file-write*").unwrap() < pinned.find("(deny file-write* (literal").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn only_full_access_profile_exempts_bin_ps_from_sandbox() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let rule = "(allow process-exec (with no-sandbox) (literal \"/bin/ps\"))\n";
        let full = build_macos_sbpl_with_vault(&ws, SandboxPolicy::FullAccess, Some(&vault)).unwrap();
        assert!(full.ends_with(rule), "{full}");
        assert_eq!(full.matches("no-sandbox").count(), 1);
        let vault_deny = full.find("(deny file-read* (subpath").unwrap();
        assert!(vault_deny < full.find(rule).unwrap(), "{full}");
        assert!(full.contains("(deny file-write* (subpath"), "{full}");

        for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
            let plain = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            assert!(!plain.contains("no-sandbox"), "{policy:?}: {plain}");
            let scoped =
                sandbox::build_macos_sbpl_scoped(&ws, policy, Some(&vault), Some(&scratch)).unwrap();
            assert!(!scoped.contains("no-sandbox"), "{policy:?}: {scoped}");
        }
    }
}
