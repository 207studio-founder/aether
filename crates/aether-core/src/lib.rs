pub mod blob;
pub mod context;
pub mod fork;
pub mod meter;
pub mod prompt;
pub mod session;
pub mod task_state;
pub mod types;

pub use blob::{BlobError, BlobStore, SpillOutcome, DEFAULT_SPILL_THRESHOLD};
pub use context::{
    auto_compact_conversation, AssembledContext, CompactionPolicy, CompactionResult,
    ContextAssembler,
};
pub use fork::{
    fork_session, sweep_expired_ephemeral_forks, ForkContextMode, ForkRequest, ForkResult,
    SessionWriteLock, DEFAULT_EPHEMERAL_MAX_AGE_SECS, DEFAULT_FORK_MAX_TOKENS,
};
pub use meter::{current_live_rss_bytes, current_rss_bytes, Meter, ModelPricing};
pub use prompt::{
    builtin_tools, estimate_tokens, system_prompt_with_external_hint, turn_zero_overhead_tokens,
    EXTERNAL_MCP_HINT, SYSTEM_PROMPT,
};
pub use session::{
    build_prepared_compaction, build_prepared_compaction_with_handoff, validate_session_id,
    BranchSummary, CompactionReport, CompactionSnapshot, NodeId, NodeKind, PreparedCompaction,
    SessionError, SessionLockBusy, SessionNode, SessionTree,
};
pub use task_state::{
    run_ledger_path, workspace_ledger_path, ActiveHypothesis, AttemptIdentity, DeadEnd,
    DeterministicGate, LedgerSource, PersistenceDrift, RequirementConflict, RequirementEntry,
    RequirementPolarity, TaskState, TaskStateError, ToolReceipt, ToolReceiptLedger, VerifiedFact,
    WorkingTarget, DEFAULT_CAPSULE_TOKENS,
};
pub use types::{ContentBlock, Message, ReasoningBlock, Role, ToolCall, ToolResult, ToolSpec, Usage};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn turn_zero_overhead_is_ultra_lean() {
        let (prompt_tok, tool_tok, total) = turn_zero_overhead_tokens();
        assert!(prompt_tok < 350, "prompt tokens too large: {prompt_tok}");
        assert!(tool_tok < 380, "tool tokens too large: {tool_tok}");
        assert!(total < 700, "total turn-0 overhead too large: {total}");
    }

    #[test]
    fn exec_tool_declares_host_and_foreground_only_within_budget() {
        let tools = builtin_tools();
        let desc = &tools[0].description;
        let host = if cfg!(target_os = "macos") {
            "macOS (BSD)"
        } else if cfg!(target_os = "linux") {
            "Linux (GNU)"
        } else if cfg!(windows) {
            "Windows (sh)"
        } else {
            "Unix"
        };
        assert!(desc.contains("bg"), "{desc}");
        assert!(desc.contains(host), "{desc}");
        let tools_json = serde_json::to_string(&tools).unwrap();
        assert!(estimate_tokens(&tools_json) <= 81, "{}", estimate_tokens(&tools_json));
    }

    #[test]
    fn windows_sh_host_hint_keeps_tool_and_turn_zero_tokens_within_budget() {
        let mut tools = builtin_tools();
        let host = if cfg!(target_os = "macos") {
            "macOS (BSD)"
        } else if cfg!(target_os = "linux") {
            "Linux (GNU)"
        } else if cfg!(windows) {
            "Windows (sh)"
        } else {
            "Unix"
        };
        tools[0].description = tools[0].description.replace(host, "Windows (sh)");
        assert!(tools[0].description.contains("Execute Windows (sh) shell command"));
        let tool_tokens = estimate_tokens(&serde_json::to_string(&tools).unwrap());
        assert!(tool_tokens <= 81, "{tool_tokens}");
        assert!(
            estimate_tokens(SYSTEM_PROMPT) + tool_tokens <= 225,
            "turn-0 exceeded 225: {}",
            estimate_tokens(SYSTEM_PROMPT) + tool_tokens
        );
    }

    #[test]
    fn blob_store_dedups_spills_and_reads_slices() {
        let dir = tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs")).unwrap();

        let small = store.spill_if_large(b"hello world", 1024).unwrap();
        assert!(matches!(small, SpillOutcome::Inline(_)));

        let mut big = String::new();
        for i in 1..=100 {
            big.push_str(&format!("log line number {i:03} with payload\n"));
        }
        let outcome1 = store.spill_if_large(big.as_bytes(), 512).unwrap();
        let outcome2 = store.spill_if_large(big.as_bytes(), 512).unwrap();

        let (h1, handle) = match outcome1 {
            SpillOutcome::Spilled { hash, handle, preview, lines, .. } => {
                assert_eq!(lines, 100);
                assert!(preview.contains("1: log line number 001"));
                assert!(preview.contains("100: log line number 100"));
                assert!(preview.contains("lines omitted"));
                (hash, handle)
            }
            _ => panic!("expected spilled"),
        };
        let h2 = match outcome2 {
            SpillOutcome::Spilled { hash, .. } => hash,
            _ => panic!("expected spilled"),
        };
        assert_eq!(h1, h2);

        let slice = store.read_slice(&handle, 45, 5).unwrap();
        assert!(slice.contains("45: log line number 045"));
        assert!(slice.contains("49: log line number 049"));
        assert!(!slice.contains("50: log line number 050"));
    }

    #[test]
    fn session_tree_rewinds_while_preserving_ancestor_prefix_hashes() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "s1").unwrap();

        let n1 = tree.append_message(Message::user_text("fix bug")).unwrap();
        let cp = tree.checkpoint("clean-base").unwrap();
        let cp_hash = tree.get(&cp).unwrap().prefix_hash;

        tree.append_message(Message::assistant_text("bad idea 1")).unwrap();
        tree.append_message(Message::assistant_text("bad idea 2")).unwrap();
        assert_eq!(tree.active_chain().len(), 4);

        let rewound = tree.rewind("clean-base", "dead-end approach").unwrap();
        let chain = tree.active_chain();
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[0].id, n1);
        assert_eq!(chain[1].id, cp);
        assert_eq!(chain[1].prefix_hash, cp_hash);
        assert_eq!(chain[2].id, rewound);
        assert_eq!(tree.branches().len(), 2);

        let reloaded = SessionTree::open_or_create(dir.path(), "s1").unwrap();
        assert_eq!(reloaded.node_count(), tree.node_count());
        assert_eq!(reloaded.head(), tree.head());
        assert_eq!(reloaded.active_chain().len(), 3);
    }

    #[test]
    fn context_assembler_preserves_prefix_until_epoch_bump() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "s2").unwrap();
        let mut assembler = ContextAssembler::new();

        tree.append_message(Message::user_text("step 1")).unwrap();
        let tool_node = tree
            .append_message(Message::tool_results(vec![ToolResult {
                tool_call_id: "c1".into(),
                name: "sh".into(),
                output: "huge output".repeat(40),
                is_error: false,
            }]))
            .unwrap();
        tree.append_message(Message::assistant_text("ok")).unwrap();

        let c1 = assembler.assemble(&tree);
        assert!(!c1.messages[1].text_content().contains("[masked"));

        tree.mask_node(&tool_node, true).unwrap();
        tree.append_message(Message::user_text("step 2")).unwrap();

        let c2 = assembler.assemble(&tree);
        assert!(c2.prefix_stability_ratio >= 0.7);
        let serialized_before = serde_json::to_string(&c2.messages[1]).unwrap();
        assert!(!serialized_before.contains("[masked stale output"));

        tree.bump_compact_epoch();
        let c3 = assembler.assemble(&tree);
        let serialized_after = serde_json::to_string(&c3.messages[1]).unwrap();
        assert!(serialized_after.contains("[masked stale output"));
    }

    #[test]
    fn meter_reports_non_zero_rss_and_formats_line() {
        let mut meter = Meter::default();
        meter.record_turn(
            4100,
            Usage {
                input_tokens: 400,
                output_tokens: 120,
                cache_read_tokens: 3600,
                cache_write_tokens: 0,
            },
        );
        assert!(current_rss_bytes() > 0);
        let line = meter.format_line();
        assert!(line.contains("turn=1"));
        assert!(line.contains("cache=90%"));
        assert!(line.contains("rss="));
    }

    #[test]
    fn task_state_capsule_stays_compact_and_roundtrips() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("task_state.json");
        let mut state = TaskState::new("t-100", "Refactor OAuth pool and pass tests");
        state.constraints.push("Keep zero comments".into());
        state.decisions.push("Use single-flight Mutex per account".into());
        state.record_changed_file("crates/aether-auth/src/pool.rs", "abcdef0123456789");
        state.record_verification("cargo test -p aether-auth: 5 passed");
        state.record_evidence("blob://112233445566");
        state.next_action = "Run workspace tests".into();
        state.save_atomic(&path).unwrap();

        let loaded = TaskState::load(&path).unwrap();
        assert_eq!(loaded, state);

        let capsule = loaded.render_handoff_capsule(2000);
        assert!(estimate_tokens(&capsule) < 500);
        assert!(capsule.contains("crates/aether-auth/src/pool.rs"));
        assert!(capsule.contains("blob://112233445566"));
    }

    #[test]
    fn tool_receipt_ledger_prevents_reexecution_across_attempts() {
        let dir = tempdir().unwrap();
        let ledger_path = dir.path().join("receipts.jsonl");
        let args = serde_json::json!({"path": "a.rs", "op": "write"});
        let key = ToolReceiptLedger::compute_key("turn1", "patch", &args, 1);

        let att1 = AttemptIdentity::new("t1", "r1", "turn1");
        let att2 = att1.next_attempt();
        assert_ne!(att1.attempt_id, att2.attempt_id);
        assert_eq!(att1.turn_id, att2.turn_id);

        {
            let mut ledger = ToolReceiptLedger::open_or_create(&ledger_path).unwrap();
            assert!(ledger.lookup(&key).is_none());
            ledger
                .record(ToolReceipt {
                    key: key.clone(),
                    attempt_id: att1.attempt_id.clone(),
                    tool_name: "patch".into(),
                    result: ToolResult {
                        tool_call_id: "call_1".into(),
                        name: "patch".into(),
                        output: "wrote a.rs".into(),
                        is_error: false,
                    },
                })
                .unwrap();
        }

        let reloaded = ToolReceiptLedger::open_or_create(&ledger_path).unwrap();
        let hit = reloaded.lookup(&key).unwrap();
        assert_eq!(hit.attempt_id, att1.attempt_id);
        assert_eq!(hit.result.output, "wrote a.rs");
    }

    #[test]
    fn deterministic_gate_skips_unchanged_ticks_with_zero_calls() {
        let dir = tempdir().unwrap();
        let mut gate = DeterministicGate::open_or_create(dir.path().join("gate.json")).unwrap();
        assert!(gate.has_material_change("routine-ci", b"status=green;rev=1").unwrap());
        assert!(!gate.has_material_change("routine-ci", b"status=green;rev=1").unwrap());
        assert!(gate.has_material_change("routine-ci", b"status=red;rev=2").unwrap());
    }

    #[test]
    fn session_id_rejects_traversal_and_persists_compact_epoch() {
        let dir = tempdir().unwrap();
        assert!(matches!(
            SessionTree::open_or_create(dir.path(), "../../escape"),
            Err(SessionError::InvalidSessionId(_))
        ));
        assert!(matches!(
            SessionTree::open_or_create(dir.path(), "/abs/path"),
            Err(SessionError::InvalidSessionId(_))
        ));

        let mut tree = SessionTree::open_or_create(dir.path(), "valid_s1-a").unwrap();
        tree.append_message(Message::user_text("hi")).unwrap();
        assert_eq!(tree.bump_compact_epoch(), 1);
        drop(tree);

        let reopened = SessionTree::open_or_create(dir.path(), "valid_s1-a").unwrap();
        assert_eq!(reopened.compact_epoch(), 1);
    }

    #[test]
    fn blob_store_detects_corruption_and_bounds_single_line_spill() {
        let dir = tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs")).unwrap();
        let huge_single_line = "x".repeat(6000);
        let spilled = store.spill_if_large(huge_single_line.as_bytes(), 3072).unwrap();
        let (hash, handle) = match spilled {
            SpillOutcome::Spilled { hash, handle, preview, .. } => {
                assert!(preview.len() < 1024);
                assert!(preview.contains("..."));
                (hash, handle)
            }
            _ => panic!("expected spilled"),
        };

        let multi_short = ("y".repeat(300) + "\n").repeat(25);
        let spilled2 = store.spill_if_large(multi_short.as_bytes(), 3072).unwrap();
        if let SpillOutcome::Spilled { preview, .. } = spilled2 {
            assert!(preview.len() < 3072);
            assert!(preview.contains("truncated single/short-line payload"));
        } else {
            panic!("expected spilled");
        }

        let blob_path = dir.path().join("blobs").join(format!("{hash}.blob"));
        std::fs::write(&blob_path, b"corrupted").unwrap();
        assert!(matches!(
            store.read_slice(&handle, 1, 10),
            Err(BlobError::IntegrityMismatch(_))
        ));
    }

    #[test]
    fn context_assembler_sanitizes_dangling_tool_use_without_bricking_session() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "dangling").unwrap();
        tree.append_message(Message::user_text("run")).unwrap();
        tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(
            ToolCall {
                id: "call_dangling".into(),
                name: "sh".into(),
                arguments: serde_json::json!({"cmd": "sleep 10"}),
            },
        )]))
        .unwrap();
        tree.append_message(Message::user_text("retry")).unwrap();

        let mut assembler = ContextAssembler::new();
        let ctx = assembler.assemble_with_system(&tree, "CUSTOM_SYS");
        assert_eq!(ctx.system_prompt, "CUSTOM_SYS");
        assert_eq!(ctx.messages.len(), 4);
        assert_eq!(ctx.messages[1].role, Role::Assistant);
        assert_eq!(ctx.messages[2].role, Role::Tool);
        match &ctx.messages[2].blocks[0] {
            ContentBlock::ToolResult(tr) => {
                assert_eq!(tr.tool_call_id, "call_dangling");
                assert!(tr.is_error);
            }
            other => panic!("expected synthetic ToolResult, got {other:?}"),
        }
        assert_eq!(ctx.messages[3].role, Role::User);
    }

    #[test]
    fn auto_compaction_shrinks_tokens_preserves_tool_pairs_and_keeps_rewind_history() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "compact-s1").unwrap();
        tree.append_message(Message::user_text("initial task: inspect auth"))
            .unwrap();
        let cp = tree.checkpoint("pre-compact-cp").unwrap();
        for i in 0..8 {
            tree.append_message(Message::user_text(format!(
                "turn {i}: {}",
                "detailed log payload ".repeat(18)
            )))
            .unwrap();
            tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(
                ToolCall {
                    id: format!("tc_{i}"),
                    name: "sh".into(),
                    arguments: serde_json::json!({"cmd": format!("echo {i}")}),
                },
            )]))
            .unwrap();
            tree.append_message(Message::tool_results(vec![ToolResult {
                tool_call_id: format!("tc_{i}"),
                name: "sh".into(),
                output: format!("out_{i}"),
                is_error: false,
            }]))
            .unwrap();
            tree.append_message(Message::assistant_text(format!("done {i}")))
                .unwrap();
        }

        let mut task_state = TaskState::new("compact-s1", "Inspect auth");
        task_state.decisions.push("Keep OAuth PKCE strict".into());

        let compact = auto_compact_conversation(&mut tree, "SYS", Some(&task_state), 400, 4)
            .unwrap()
            .expect("expected compaction above 400 tokens threshold");
        assert!(
            compact.after_tokens < compact.before_tokens,
            "before={} after={}",
            compact.before_tokens,
            compact.after_tokens
        );

        let mut assembler = ContextAssembler::new();
        let ctx = assembler.assemble_with_system(&tree, "SYS");
        assert!(ctx.messages[0].text_content().contains("Keep OAuth PKCE strict"));
        assert!(ctx.messages.last().unwrap().text_content().contains("done 7"));
        for w in ctx.messages.windows(2) {
            if w[1].role == Role::Tool {
                assert_eq!(w[0].role, Role::Assistant);
            }
        }

        let reloaded = SessionTree::open_or_create(dir.path(), "compact-s1").unwrap();
        let ctx2 = ContextAssembler::new().assemble_with_system(&reloaded, "SYS");
        assert_eq!(ctx.messages.len(), ctx2.messages.len());

        let mut rw = reloaded;
        rw.rewind("pre-compact-cp", "test rewind").unwrap();
        let rw_ctx = ContextAssembler::new().assemble_with_system(&rw, "SYS");
        assert_eq!(rw_ctx.messages.len(), 2, "{:?}", rw_ctx.messages);
        assert!(
            rw_ctx.messages[0].text_content().contains("initial task"),
            "{:?}",
            rw_ctx.messages
        );
        assert!(
            rw_ctx.messages[1].text_content().contains("test rewind"),
            "{:?}",
            rw_ctx.messages
        );
        let _ = cp;
    }

    #[test]
    fn compaction_preserves_tool_pairs_and_post_compaction_prefix_stability() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "compact-edge").unwrap();
        let mut assembler = ContextAssembler::new();

        tree.append_message(Message::user_text("initial goal")).unwrap();
        for i in 1..=6 {
            tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(
                ToolCall {
                    id: format!("call_{i}"),
                    name: "sh".into(),
                    arguments: serde_json::json!({ "cmd": format!("echo {i}") }),
                },
            )]))
            .unwrap();
            tree.append_message(Message::tool_results(vec![ToolResult {
                tool_call_id: format!("call_{i}"),
                name: "sh".into(),
                output: format!("output_{i}"),
                is_error: false,
            }]))
            .unwrap();
        }
        let _ = assembler.assemble(&tree);

        let report = tree
            .compact_active_chain(3, "[COMPACTED_CONTEXT]\ngoal: initial goal\n".into())
            .unwrap();
        assert!(report.dropped_nodes >= 1);
        assert_eq!(report.compact_epoch, 1);

        let after_compact = assembler.assemble(&tree);
        assert_eq!(after_compact.cache_anchor_index, Some(0));
        assert_eq!(after_compact.compact_epoch, 1);
        let mut seen_tool_uses = std::collections::HashSet::new();
        for msg in &after_compact.messages {
            for id in msg.tool_use_ids() {
                seen_tool_uses.insert(id.to_string());
            }
            for id in msg.tool_result_ids() {
                assert!(
                    seen_tool_uses.contains(id),
                    "orphaned tool_result {id} after compaction"
                );
            }
        }
        assert!(after_compact.messages.len() >= 5);

        let frozen_prefix = after_compact.messages.clone();
        tree.append_message(Message::user_text("follow up 1")).unwrap();
        let t1 = assembler.assemble(&tree);
        assert_eq!(t1.messages[..frozen_prefix.len()], frozen_prefix[..]);
        assert!(t1.prefix_stability_ratio >= 0.8);

        tree.append_message(Message::assistant_text("reply 1")).unwrap();
        let t2 = assembler.assemble(&tree);
        assert_eq!(t2.messages[..frozen_prefix.len()], frozen_prefix[..]);
        assert!(t2.prefix_stability_ratio >= 0.85);
    }

    #[test]
    fn background_compaction_snapshot_commits_forward_turns_and_rejects_rewind() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "bg-compact").unwrap();
        let ts = TaskState::new("bg-compact", "Long task");
        for i in 1..=12 {
            tree.append_message(Message::user_text(format!("u{i}"))).unwrap();
            if i == 3 {
                tree.checkpoint("before-bg").unwrap();
            }
            tree.append_message(Message::assistant_text(format!("a{i}"))).unwrap();
        }
        let snap = tree.prepare_compaction_snapshot(4, &ts).unwrap();
        let prepared = build_prepared_compaction(snap);

        tree.append_message(Message::user_text("u13-concurrent")).unwrap();
        let committed = tree
            .commit_prepared_compaction(prepared.clone(), ts.active_conflicts.len())
            .unwrap();
        assert!(committed.is_some());
        let mut assembler = ContextAssembler::new();
        let ctx = assembler.assemble(&tree);
        assert!(ctx
            .messages
            .iter()
            .any(|m| m.text_content().contains("u13-concurrent")));

        let stale_snap = tree.prepare_compaction_snapshot(4, &ts).unwrap();
        let stale_prepared = build_prepared_compaction(stale_snap);
        tree.rewind("before-bg", "rewind").unwrap();
        let rejected = tree
            .commit_prepared_compaction(stale_prepared, ts.active_conflicts.len())
            .unwrap();
        assert!(rejected.is_none());
    }

    #[test]
    fn compaction_evicts_stale_media_and_repairs_dangling_tool_use() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "media-repair").unwrap();
        tree.append_message(Message::user_with_media(
            "img1",
            vec![("image/png".into(), "AAAA".repeat(200))],
        ))
        .unwrap();
        tree.append_message(Message::assistant_text("ok1")).unwrap();
        tree.append_message(Message::user_with_media(
            "img2",
            vec![("image/png".into(), "BBBB".repeat(200))],
        ))
        .unwrap();
        tree.append_message(Message::assistant_text("ok2")).unwrap();
        tree.append_message(Message::user_with_media(
            "img3",
            vec![("image/png".into(), "CCCC".repeat(200))],
        ))
        .unwrap();
        tree.append_message(Message::assistant_text("ok3")).unwrap();
        tree.append_message(Message::user_text("u4")).unwrap();
        tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(
            ToolCall {
                id: "dangling_1".into(),
                name: "sh".into(),
                arguments: serde_json::json!({ "cmd": "pwd" }),
            },
        )]))
        .unwrap();

        let repaired = tree.repair_dangling_tool_uses().unwrap();
        assert_eq!(repaired, 1);

        let report = tree.compact_active_chain(7, "summary".into()).unwrap();
        assert!(report.evicted_media >= 1);
    }

    #[test]
    fn requirement_conflict_and_persistence_drift_are_detected_and_pinned() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("lib.rs");
        std::fs::write(&file_path, b"pub fn a() {}\n").unwrap();
        let orig_hash = blake3::hash(b"pub fn a() {}\n").to_hex().to_string();

        let mut ts = TaskState::new("conflict-1", "Keep standalone CLI");
        ts.record_changed_file("lib.rs", orig_hash);
        assert!(ts
            .ingest_instruction("always keep standalone CLI independent", "user")
            .is_empty());
        let conflicts = ts.ingest_instruction("never keep standalone CLI independent", "steer");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(ts.active_conflicts.len(), 1);

        std::fs::write(&file_path, b"pub fn b() {}\n").unwrap();
        let drifts = ts.detect_persistence_drift(dir.path());
        assert_eq!(drifts.len(), 1);
        assert_eq!(drifts[0].kind, "modified_externally");

        let capsule = ts.render_handoff_capsule(2000);
        assert!(capsule.contains("active_conflicts:"));
        assert!(capsule.contains("persistence_drifts:"));
    }

    #[test]
    fn evict_before_compaction_preserves_ancestors_of_overwritten_checkpoint_labels() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "cp-overwrite").unwrap();
        let early_msg = tree
            .append_message(Message::user_text("early important context"))
            .unwrap();
        let cp1 = tree.checkpoint("milestone").unwrap();
        let mid_msg = tree
            .append_message(Message::user_text("middle step"))
            .unwrap();
        let _cp2 = tree.checkpoint("milestone").unwrap();
        let _recent1 = tree
            .append_message(Message::user_text("recent 1"))
            .unwrap();
        let _recent2 = tree
            .append_message(Message::user_text("recent 2"))
            .unwrap();

        let _report = tree.compact_active_chain(1, "summary".into()).unwrap();
        if let Some(node) = tree.get(&early_msg) {
            match &node.payload {
                NodeKind::Message { message } => assert!(
                    !message.blocks.is_empty(),
                    "ancestor of overwritten checkpoint {cp1} must not be evicted"
                ),
                other => panic!("unexpected payload: {other:?}"),
            }
        } else {
            panic!("missing early_msg node");
        }
        let _ = mid_msg;
    }

    #[test]
    fn compaction_policy_defaults_fit_large_context_windows() {
        let p = CompactionPolicy::default();
        assert_eq!(p.pre_compact_tokens, 0);
        assert_eq!(p.high_water_tokens, 0);
        assert_eq!(p.keep_recent_messages, 16);
        assert_eq!(p.min_turns_between_compactions, 4);
    }

    #[test]
    fn compaction_preserves_findings_action_trace_and_carries_forward_prior_handoff() {
        let dir = tempdir().unwrap();
        let mut tree = SessionTree::open_or_create(dir.path(), "handoff-mem").unwrap();
        let ts = TaskState::new("t-mem", "Audit auth.rs cleanly");

        tree.append_message(Message::user_text("Inspect auth.rs"))
            .unwrap();
        tree.append_message(Message::assistant_blocks(vec![
            ContentBlock::Text {
                text: "Verified lines 3506..4100 contain session issuance tests".into(),
            },
            ContentBlock::ToolUse(ToolCall {
                id: "c1".into(),
                name: "sh".into(),
                arguments: serde_json::json!({"cmd": "sed -n '3506,4100p' auth.rs"}),
            }),
        ]))
        .unwrap();
        tree.append_message(Message::tool_results(vec![ToolResult {
            tool_call_id: "c1".into(),
            name: "sh".into(),
            output: "ok".into(),
            is_error: false,
        }]))
        .unwrap();
        tree.append_message(Message::assistant_blocks(vec![ContentBlock::ToolUse(
            ToolCall {
                id: "c2".into(),
                name: "patch".into(),
                arguments: serde_json::json!({"op": "read", "path": "auth.rs", "start_line": 4101, "end_line": 4400}),
            },
        )]))
        .unwrap();
        tree.append_message(Message::tool_results(vec![ToolResult {
            tool_call_id: "c2".into(),
            name: "patch".into(),
            output: "ok".into(),
            is_error: false,
        }]))
        .unwrap();
        tree.append_message(Message::user_text("continue")).unwrap();

        let snap1 = tree.prepare_compaction_snapshot(1, &ts).unwrap();
        let prep1 = build_prepared_compaction_with_handoff(
            snap1,
            Some("1) Read auth.rs L3506-4400\n2) Keep what_needs_nothing test"),
        );
        assert!(prep1.summary.contains("handoff_summary:"));
        assert!(prep1.summary.contains("1) Read auth.rs L3506-4400"));
        assert!(prep1
            .summary
            .contains("Verified lines 3506..4100 contain session issuance tests"));
        assert!(prep1
            .summary
            .contains("sh: sed -n '3506,4100p' auth.rs"));
        assert!(prep1
            .summary
            .contains("patch(read auth.rs L4101..4400)"));

        tree.commit_prepared_compaction(prep1, 0).unwrap();

        tree.append_message(Message::assistant_blocks(vec![
            ContentBlock::Text {
                text: "Confirmed lines 4401..5000 duplicates ready to prune".into(),
            },
            ContentBlock::ToolUse(ToolCall {
                id: "c3".into(),
                name: "sh".into(),
                arguments: serde_json::json!({"cmd": "sed -n '4401,5000p' auth.rs"}),
            }),
        ]))
        .unwrap();
        tree.append_message(Message::tool_results(vec![ToolResult {
            tool_call_id: "c3".into(),
            name: "sh".into(),
            output: "ok".into(),
            is_error: false,
        }]))
        .unwrap();
        tree.append_message(Message::user_text("next batch")).unwrap();

        let snap2 = tree.prepare_compaction_snapshot(1, &ts).unwrap();
        let prep2 = build_prepared_compaction(snap2);
        assert!(prep2.summary.contains("1) Read auth.rs L3506-4400"));
        assert!(prep2
            .summary
            .contains("Verified lines 3506..4100 contain session issuance tests"));
        assert!(prep2
            .summary
            .contains("Confirmed lines 4401..5000 duplicates ready to prune"));
        assert!(prep2.summary.contains("sh: sed -n '3506,4100p' auth.rs"));
        assert!(prep2.summary.contains("sh: sed -n '4401,5000p' auth.rs"));
    }
}
