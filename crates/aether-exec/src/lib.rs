pub mod apply_patch_cli;
pub mod compact;
pub mod driver;
pub mod executor;
mod hook_runner;
#[cfg(windows)]
mod job;
pub mod job_client;
#[cfg(any(windows, test))]
pub(crate) mod job_tree;
pub mod patch;
pub mod shell;
pub mod snapshot;
pub mod status;
pub mod supervisor;
pub mod workspace_watch;

pub use aether_policy::{
    authorize_operator_root, build_macos_sbpl, build_macos_sbpl_with_vault,
    effective_capability_line, is_mutating_shell_cmd, macos_seatbelt_available, sanitize_sbpl_path,
    HookError, HooksConfig, OperatorRootGuards, OperatorRootKind, PolicyError, PolicyGate,
    SandboxConfig, SandboxError, SandboxPolicy,
};
pub use apply_patch_cli::run_apply_patch_stdin;
pub use compact::{
    compact_cargo_text, compact_git_diff_text, compact_rg_text, compact_shell_output,
    fold_output_lossless,
};
pub use driver::{
    builtin_manifests, compose_prompt, parse_transport_line, verify_native_zero_tax, AuthBoundary,
    DriverCapabilities, DriverError, DriverEvent, DriverManifest, DriverSessionSpec, InjectionMode,
    SubprocessDriver, TransportKind,
};
pub use executor::{
    ApprovalDecision, ApprovalFn, ApprovalFuture, BatchOutcome, ExecContext, ToolExecutor,
};
pub use hook_runner::HookRunner;
#[cfg(windows)]
pub use job::{
    wrap_child_in_kill_on_close_job, wrap_std_child_in_kill_on_close_job, WindowsJobGuard,
};
pub use job_client::{
    format_job_completion, format_job_ticket, load_job, new_job_id, start_detached_job,
    tail_job_log, validate_job_id, wait_job, AsyncJobRecord, AsyncJobSpec, AsyncJobState,
    BG_RUNNER_SUBCOMMAND,
};
pub use patch::{apply_patch, line_hash2, read_hashlines, PatchError, PatchOp, PatchOutcome};
pub use shell::{
    demote_windows_apps_path_entries, probe_host_shell, run_shell, run_shell_cancellable,
    run_shell_supervised, run_shell_supervised_full, run_shell_supervised_in_cwd,
    run_shell_supervised_options, run_shell_supervised_tracked, run_shell_with_options,
    run_shell_with_vault, windows_apps_precedes_native_in_path, HostShellProbe, ShellError,
    ShellOutcome, AETHER_JOB_DIR_ENV, AETHER_LEDGER_PATH_ENV,
};
pub use snapshot::WorkspaceSnapshotter;
pub use status::{exec_cmd_key, unix_ms_now, ExecPhase, ExecStatusRecord};
pub use supervisor::{
    CancelScope, ControlCmd, LineFramer, SpawnSpec, SupervisedProcess, SupervisorEvent,
    SupervisorLauncher, SUPERVISOR_SUBCOMMAND,
};
pub use workspace_watch::{
    format_conflict_advisory, ExternalConflictKind, ExternalFileConflict, WorkspaceFileWatch,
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

        std::fs::write(dir.path().join("f.txt"), "three\n").unwrap();
        let other_cmd = exec
            .execute_one(ToolCall {
                id: "c6".into(),
                name: "sh".into(),
                arguments: json!({"cmd": "echo checking"}),
            })
            .await;
        assert!(
            other_cmd.output.contains("[workspace-conflict]")
                && other_cmd.output.contains("f.txt (modified)"),
            "{}",
            other_cmd.output
        );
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
    #[test]
    fn fd_sweep_limit_exceeds_4096_when_rlimit_allows() {
        let limit = crate::supervisor::compute_fd_sweep_limit();
        assert!((1024..=65536).contains(&limit), "unexpected fd sweep limit: {limit}");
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
}
