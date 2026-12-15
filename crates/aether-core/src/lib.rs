pub mod blob;
pub mod context;
pub mod meter;
pub mod prompt;
pub mod session;
pub mod task_state;
pub mod types;

pub use blob::{BlobError, BlobStore, SpillOutcome, DEFAULT_SPILL_THRESHOLD};
pub use context::{AssembledContext, ContextAssembler};
pub use meter::{current_rss_bytes, Meter, ModelPricing};
pub use prompt::{builtin_tools, estimate_tokens, turn_zero_overhead_tokens, SYSTEM_PROMPT};
pub use session::{validate_session_id, BranchSummary, NodeId, NodeKind, SessionError, SessionNode, SessionTree};
pub use task_state::{AttemptIdentity, DeterministicGate, TaskState, TaskStateError, ToolReceipt, ToolReceiptLedger};
pub use types::{ContentBlock, Message, Role, ToolCall, ToolResult, ToolSpec, Usage};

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
}
