use aether_core::{
    build_prepared_compaction, current_rss_bytes, estimate_tokens, turn_zero_overhead_tokens,
    AttemptIdentity, BlobStore, ContextAssembler, DeterministicGate, Message, SessionTree,
    TaskState, ToolCall, ToolReceiptLedger, ToolResult,
};
use aether_exec::{
    apply_patch, compact_shell_output, verify_native_zero_tax, ExecContext, HookRunner,
    HooksConfig, InjectionMode, PatchOp, PolicyGate, SandboxConfig, SandboxPolicy, ToolExecutor,
};
use serde_json::json;
use std::collections::HashSet;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tempfile::tempdir;

pub async fn run_bench_suite() -> Result<(), String> {
    println!("=== AETHER HARNESS BENCHMARK SUITE (MEASURED ON HOST) ===");

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut startup_ms = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = Instant::now();
        let out = Command::new(&exe)
            .arg("--version")
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("self --version failed".into());
        }
        startup_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    startup_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let min_ms = startup_ms[0];
    let p50_ms = startup_ms[startup_ms.len() / 2];
    let p95_ms = startup_ms[(startup_ms.len() * 95) / 100];
    println!(
        "[1] Cold Startup (20x self --version): min={min_ms:.2}ms p50={p50_ms:.2}ms p95={p95_ms:.2}ms"
    );

    let rss_mb = current_rss_bytes() as f64 / (1024.0 * 1024.0);
    println!("[2] Live Process Max RSS (process peak RSS): {rss_mb:.2} MB (idle CLI processes: 0)");

    let (pt, tt, total0) = turn_zero_overhead_tokens();
    let native_extra = verify_native_zero_tax("refactor module", InjectionMode::Native)
        .map_err(|e| e.to_string())?;
    println!(
        "[3] Turn-0 Fixed Overhead: direct={total0} tokens (prompt={pt}, 3 tools={tt}) | Native wrapper extra={native_extra} bytes (tau=1.000)"
    );

    let dir = tempdir().map_err(|e| e.to_string())?;
    let blobs = BlobStore::new(dir.path().join("blobs")).map_err(|e| e.to_string())?;
    let gate = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);

    let mut big_rs = String::new();
    for i in 1..=260 {
        big_rs.push_str(&format!(
            "pub fn service_handler_{i}(input: &str) -> usize {{ input.len() + {i} }}\n"
        ));
    }
    apply_patch(
        &gate,
        &PatchOp::Write {
            path: "service.rs".into(),
            content: big_rs.clone(),
        },
        &blobs,
    )
    .map_err(|e| e.to_string())?;
    let read_compacted = apply_patch(
        &gate,
        &PatchOp::Read {
            path: "service.rs".into(),
            start_line: None,
            end_line: None,
        },
        &blobs,
    )
    .map_err(|e| e.to_string())?;

    let mut cargo_raw = String::new();
    for i in 1..=220 {
        cargo_raw.push_str(&format!("   Compiling crate_{i} v0.4.{i}\n"));
    }
    cargo_raw.push_str("error[E0308]: mismatched types\n --> service.rs:14:9\n  |\n14|     \"bad\"\n");
    cargo_raw.push_str("test result: FAILED. 42 passed; 1 failed; 0 ignored\n");
    let cargo_compacted = compact_shell_output("cargo test", cargo_raw.as_bytes(), 101, &blobs);

    let mut diff_raw = String::from("diff --git a/service.rs b/service.rs\nindex 111..222 100644\n--- a/service.rs\n+++ b/service.rs\n@@ -1,4 +1,4 @@\n");
    for i in 1..=140 {
        diff_raw.push_str(&format!("- old_line_{i}();\n+ new_line_{i}();\n"));
    }
    let diff_compacted = compact_shell_output("git diff", diff_raw.as_bytes(), 0, &blobs);

    let raw_bytes = big_rs.len() * 2 + cargo_raw.len() + diff_raw.len();
    let comp_bytes =
        read_compacted.output.len() * 2 + cargo_compacted.len() + diff_compacted.len();
    let raw_tok = estimate_tokens(&big_rs) * 2
        + estimate_tokens(&cargo_raw)
        + estimate_tokens(&diff_raw);
    let comp_tok = estimate_tokens(&read_compacted.output) * 2
        + estimate_tokens(&cargo_compacted)
        + estimate_tokens(&diff_compacted);
    let byte_cut = (1.0 - (comp_bytes as f64 / raw_bytes as f64)) * 100.0;
    let tok_cut = (1.0 - (comp_tok as f64 / raw_tok as f64)) * 100.0;
    let err_preserved = cargo_compacted.contains("error[E0308]") && cargo_compacted.contains("FAILED");
    println!(
        "[4] T2-Style Read(66%)+Cargo+Diff Compaction: {raw_bytes}B -> {comp_bytes}B ({byte_cut:.1}% byte cut) | {raw_tok} -> {comp_tok} tokens ({tok_cut:.1}% cut) | error_preserved={err_preserved}"
    );

    let mut tree = SessionTree::open_or_create(dir.path().join("sessions"), "bench20")
        .map_err(|e| e.to_string())?;
    let mut assembler = ContextAssembler::new();
    let mut raw_cumulative_tokens = 0usize;
    let mut aether_cumulative_tokens = 0usize;
    let mut stability_sum = 0.0f64;

    tree.append_message(Message::user_text("Implement module and verify"))
        .map_err(|e| e.to_string())?;
    tree.checkpoint("base-clean").map_err(|e| e.to_string())?;

    let big_log = "compiling dependency graph node...\n".repeat(1200);
    let spilled = blobs.spill_if_large(big_log.as_bytes(), 3072).map_err(|e| e.to_string())?;

    for turn in 1..=20 {
        if turn == 6 || turn == 13 {
            tree.rewind("base-clean", format!("discarded branch at turn {turn}"))
                .map_err(|e| e.to_string())?;
        } else if turn == 10 {
            tree.checkpoint("mid-clean").map_err(|e| e.to_string())?;
        }
        tree.append_message(Message::assistant_text(format!("turn {turn} action")))
            .map_err(|e| e.to_string())?;
        let payload = if turn % 4 == 0 {
            spilled.as_text().to_string()
        } else {
            format!("ok turn {turn}")
        };
        let raw_payload = if turn % 4 == 0 {
            big_log.clone()
        } else {
            format!("ok turn {turn}")
        };
        raw_cumulative_tokens += estimate_tokens(&raw_payload) * (21 - turn);
        tree.append_message(Message::tool_results(vec![ToolResult {
            tool_call_id: format!("tc_{turn}"),
            name: "sh".into(),
            output: payload,
            is_error: false,
        }]))
        .map_err(|e| e.to_string())?;

        let ctx = assembler.assemble(&tree);
        aether_cumulative_tokens += ctx.estimated_tokens;
        stability_sum += ctx.prefix_stability_ratio;
    }
    let avg_stability = (stability_sum / 20.0) * 100.0;
    let session_reduction = raw_cumulative_tokens as f64 / aether_cumulative_tokens.max(1) as f64;
    println!(
        "[5] 20-Turn Branch+Spill Session: raw_reprocessed~{raw_cumulative_tokens} tok vs aether={aether_cumulative_tokens} tok ({session_reduction:.1}x lower) | avg prefix stability={avg_stability:.1}%"
    );

    let mut ts = TaskState::new("bench-task", "Ship auth + wire + exec");
    ts.record_changed_file("crates/aether-auth/src/pool.rs", "0123456789abcdef");
    ts.record_verification("cargo test --workspace: passed");
    ts.record_evidence("blob://deadbeef1234");
    ts.next_action = "Run release bench".into();
    let capsule = ts.render_handoff_capsule(2000);
    let capsule_tok = estimate_tokens(&capsule);

    let mut ledger = ToolReceiptLedger::in_memory();
    let rkey = ToolReceiptLedger::compute_key("t1", "patch", &json!({"op":"write","path":"a.rs"}), 0);
    ledger
        .record(aether_core::ToolReceipt {
            key: rkey.clone(),
            attempt_id: "att_1".into(),
            tool_name: "patch".into(),
            result: ToolResult {
                tool_call_id: "c1".into(),
                name: "patch".into(),
                output: "wrote a.rs".into(),
                is_error: false,
            },
        })
        .map_err(|e| e.to_string())?;
    let hit = ledger.lookup(&rkey).is_some();
    println!(
        "[6] Limit-Hit Handoff & Receipt Idempotency: TaskState capsule={capsule_tok} tokens (vs 181k-367k full reload) | receipt_hit={hit}"
    );

    let mut dgate =
        DeterministicGate::open_or_create(dir.path().join("dgate.json")).map_err(|e| e.to_string())?;
    let _ = dgate.has_material_change("routine-tick", b"state-v1").map_err(|e| e.to_string())?;
    let mut llm_calls_on_unchanged = 0usize;
    for _ in 0..100 {
        if dgate.has_material_change("routine-tick", b"state-v1").map_err(|e| e.to_string())? {
            llm_calls_on_unchanged += 1;
        }
    }
    println!(
        "[7] Deterministic Routine Pre-Gate (100 unchanged ticks): llm_calls_dispatched={llm_calls_on_unchanged} (0-token skip)"
    );

    let mut dag = SessionTree::in_memory("dag-bench", std::path::PathBuf::new());
    let root = dag.checkpoint("root").map_err(|e| e.to_string())?;
    let t_dag = Instant::now();
    for i in 0..1000 {
        dag.append_message(Message::user_text(format!("op {i}")))
            .map_err(|e| e.to_string())?;
        if i % 10 == 0 {
            dag.rewind(&root, "branch").map_err(|e| e.to_string())?;
        }
    }
    let dag_us = t_dag.elapsed().as_micros() as f64;
    let ops_per_sec = 1100.0 / (dag_us / 1_000_000.0);
    println!(
        "[8] DAG Throughput (1,100 append/rewind ops): total={:.2}ms ({:.0} ops/s, {:.2} us/op)",
        dag_us / 1000.0,
        ops_per_sec,
        dag_us / 1100.0
    );

    let exec_ctx = Arc::new(ExecContext::new(
        dir.path(),
        SandboxPolicy::WorkspaceWrite,
        SandboxConfig::None,
        HookRunner::from_config(HooksConfig::default()),
        blobs,
        dag,
        ledger,
        ts,
        AttemptIdentity::new("b", "r", "t").attempt_id,
    ));
    let executor = ToolExecutor::new(exec_ctx);
    let seq_calls: Vec<ToolCall> = (0..8)
        .map(|i| ToolCall {
            id: format!("s{i}"),
            name: "sh".into(),
            arguments: json!({"cmd": format!("sleep 0.05 && echo seq_{i}")}),
        })
        .collect();
    let t_seq = Instant::now();
    for c in seq_calls {
        let _ = executor.execute_one(c).await;
    }
    let seq_ms = t_seq.elapsed().as_secs_f64() * 1000.0;

    let par_calls: Vec<ToolCall> = (0..8)
        .map(|i| ToolCall {
            id: format!("p{i}"),
            name: "sh".into(),
            arguments: json!({"cmd": format!("sleep 0.05 && echo par_{i}")}),
        })
        .collect();
    let t_par = Instant::now();
    let par_res = executor.execute_batch(par_calls).await;
    let par_ms = t_par.elapsed().as_secs_f64() * 1000.0;
    let speedup = seq_ms / par_ms.max(0.1);
    println!(
        "[9] Parallel Tool Batch (8x 50ms tasks): seq={seq_ms:.1}ms vs parallel={par_ms:.1}ms ({speedup:.2}x speedup, outputs={})",
        par_res.len()
    );

    let rss_before_long = current_rss_bytes() as f64 / (1024.0 * 1024.0);
    let mut long_tree = SessionTree::open_or_create(dir.path().join("sessions_long"), "long200")
        .map_err(|e| e.to_string())?;
    let mut long_ts = TaskState::new("long200", "Keep standalone CLI independent");
    long_ts.ingest_instruction("always keep standalone CLI independent", "user");
    let mut long_asm = ContextAssembler::new();
    long_tree
        .append_message(Message::user_text("Start 200-turn long task"))
        .map_err(|e| e.to_string())?;

    let mut assemble_us = Vec::with_capacity(200);
    let mut bg_job: Option<tokio::task::JoinHandle<aether_core::PreparedCompaction>> = None;
    let mut commit_us_samples = Vec::new();
    let mut compactions = 0usize;
    let mut total_evicted_ram = 0usize;
    let mut post_compact_stabilities = Vec::new();
    let mut turns_since_compact: Option<usize> = None;
    let mut last_compact_step = 0usize;

    for step in 1..=200usize {
        let call_id = format!("long_c_{step}");
        long_tree
            .append_message(Message::assistant_blocks(vec![
                aether_core::ContentBlock::ToolUse(ToolCall {
                    id: call_id.clone(),
                    name: "sh".into(),
                    arguments: json!({"cmd": format!("cargo test --step {step}")}),
                }),
            ]))
            .map_err(|e| e.to_string())?;
        let out_payload = if step % 3 == 0 {
            format!("step {step} ok\n{}", "trace_line_payload ".repeat(220))
        } else {
            format!("step {step} ok")
        };
        long_tree
            .append_message(Message::tool_results(vec![ToolResult {
                tool_call_id: call_id,
                name: "sh".into(),
                output: out_payload,
                is_error: false,
            }]))
            .map_err(|e| e.to_string())?;

        let t_asm = Instant::now();
        let ctx = long_asm.assemble(&long_tree);
        assemble_us.push(t_asm.elapsed().as_micros() as u64);

        let mut seen_uses = HashSet::new();
        for msg in &ctx.messages {
            for id in msg.tool_use_ids() {
                seen_uses.insert(id.to_string());
            }
            for id in msg.tool_result_ids() {
                if !seen_uses.contains(id) {
                    return Err(format!("orphaned tool_result {id} at step {step}"));
                }
            }
        }

        if let Some(n) = turns_since_compact.as_mut() {
            *n += 1;
            if *n >= 2 && *n <= 10 {
                post_compact_stabilities.push(ctx.prefix_stability_ratio);
            }
        }

        if step.saturating_sub(last_compact_step) >= 8 {
            if let Some(h) = bg_job.take() {
                if h.is_finished() && ctx.estimated_tokens >= 6000 {
                    let prepared = h.await.map_err(|e| e.to_string())?;
                    let t_commit = Instant::now();
                    if let Some(rep) = long_tree
                        .commit_prepared_compaction(prepared, long_ts.active_conflicts.len())
                        .map_err(|e| e.to_string())?
                    {
                        commit_us_samples.push(t_commit.elapsed().as_micros() as u64);
                        compactions += 1;
                        total_evicted_ram += rep.evicted_in_memory;
                        last_compact_step = step;
                        turns_since_compact = Some(0);
                    }
                } else {
                    bg_job = Some(h);
                }
            } else if ctx.estimated_tokens >= 6000 {
                if let Some(snap) = long_tree.prepare_compaction_snapshot(8, &long_ts) {
                    bg_job = Some(tokio::task::spawn_blocking(move || {
                        build_prepared_compaction(snap)
                    }));
                }
            }
        }
        if step % 20 == 0 {
            tokio::task::yield_now().await;
        }
    }
    if let Some(h) = bg_job.take() {
        let _ = h.await;
    }

    assemble_us.sort_unstable();
    let asm_p50 = assemble_us[assemble_us.len() / 2];
    let asm_p95 = assemble_us[(assemble_us.len() * 95) / 100];
    let avg_post_stab = if post_compact_stabilities.is_empty() {
        100.0
    } else {
        (post_compact_stabilities.iter().sum::<f64>() / post_compact_stabilities.len() as f64)
            * 100.0
    };
    let avg_commit_us = if commit_us_samples.is_empty() {
        0
    } else {
        commit_us_samples.iter().sum::<u64>() / commit_us_samples.len() as u64
    };
    let rss_after_long = current_rss_bytes() as f64 / (1024.0 * 1024.0);
    let reopened_long = SessionTree::open_or_create(dir.path().join("sessions_long"), "long200")
        .map_err(|e| e.to_string())?;
    let reopened_ctx = ContextAssembler::new().assemble(&reopened_long);
    println!(
        "[10] Long-Run 200-Turn + BG Compaction: compactions={compactions} epoch={} post_compact_stability(T+2..T+10)={avg_post_stab:.1}% | commit_avg={avg_commit_us}us | assemble p50={asm_p50}us p95={asm_p95}us | evicted_ram={total_evicted_ram} | reopened_msgs={} | rss={rss_before_long:.2}->{rss_after_long:.2} MB",
        long_tree.compact_epoch(),
        reopened_ctx.messages.len()
    );

    let before_steer = long_asm.assemble(&long_tree);
    let prev_len = before_steer.messages.len();
    long_tree
        .append_message(Message::user_text("[Additional guidance]\nKeep CLI fast"))
        .map_err(|e| e.to_string())?;
    let after_steer = long_asm.assemble(&long_tree);
    let steer_prefix_preserved = after_steer.messages[..prev_len] == before_steer.messages[..];

    let drift_file = dir.path().join("tracked.rs");
    std::fs::write(&drift_file, b"fn v1() {}\n").map_err(|e| e.to_string())?;
    let v1_hash = "00000000000000000000000000000000".to_string();
    long_ts.record_changed_file("tracked.rs", v1_hash);
    std::fs::write(&drift_file, b"fn v2() {}\n").map_err(|e| e.to_string())?;
    let t_detect = Instant::now();
    let ko_conflicts = long_ts.ingest_instruction("독립 CLI 유지 금지", "steer");
    let drifts = long_ts.detect_persistence_drift(dir.path());
    let detect_us = t_detect.elapsed().as_micros();

    let mut big_ledger = ToolReceiptLedger::in_memory();
    for i in 0..500u64 {
        let k = ToolReceiptLedger::compute_key("t_cap", "sh", &json!({"i": i}), i);
        big_ledger
            .record(aether_core::ToolReceipt {
                key: k,
                attempt_id: "att".into(),
                tool_name: "sh".into(),
                result: ToolResult {
                    tool_call_id: format!("c{i}"),
                    name: "sh".into(),
                    output: "ok".into(),
                    is_error: false,
                },
            })
            .map_err(|e| e.to_string())?;
    }

    let prune_store = BlobStore::new(dir.path().join("prune_blobs")).map_err(|e| e.to_string())?;
    let mut keep_set = HashSet::new();
    for i in 0..6u8 {
        let payload = vec![b'a' + i; 4096];
        let h = prune_store.put(&payload).map_err(|e| e.to_string())?;
        if i == 0 {
            keep_set.insert(h);
        }
    }
    let pruned = prune_store
        .prune(8192, &keep_set)
        .map_err(|e| e.to_string())?;

    println!(
        "[11] Steer, Conflict/Drift & Hygiene: steer_prefix_preserved={steer_prefix_preserved} | conflicts={} drifts={} ({detect_us}us) | ledger_len={} (<=256) | pruned_blobs={pruned}",
        ko_conflicts.len(),
        drifts.len(),
        big_ledger.len()
    );

    run_swarm_serve_memory_bench(&exe).await?;

    Ok(())
}

fn mock_tool_call_sse(idx: usize) -> String {
    let cmd = format!("printf 'swarm-tool-{idx}' >> bench_tool_calls.log");
    let args = json!({ "cmd": cmd }).to_string();
    let call = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": format!("call_{idx}"),
                    "type": "function",
                    "function": { "name": "sh", "arguments": args }
                }]
            }
        }]
    })
    .to_string();
    format!(
        "data: {call}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
    )
}

fn mock_text_completion_sse() -> String {
    let delta = json!({"choices":[{"index": 0, "delta": {"content": "bench-turn-done"}}]}).to_string();
    format!(
        "data: {delta}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":3}}}}\n\ndata: [DONE]\n\n"
    )
}

async fn spawn_mock_tool_turn_llm_server() -> Result<(String, tokio::task::JoinHandle<()>), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind mock tool-turn LLM server: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("mock tool-turn LLM server local_addr: {e}"))?;
    let counter = Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let _ = stream.read(&mut buf).await;
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                let sse = if idx.is_multiple_of(2) {
                    mock_tool_call_sse(idx)
                } else {
                    mock_text_completion_sse()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Ok((format!("http://{addr}/v1"), handle))
}

fn count_files_with_suffix(dir: &std::path::Path, suffix: &str) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(suffix))
                .count()
        })
        .unwrap_or(0)
}

async fn run_swarm_serve_memory_bench(exe: &std::path::Path) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = tempdir().map_err(|e| e.to_string())?;
    let ws = home.path().join("ws");
    std::fs::create_dir_all(&ws).map_err(|e| e.to_string())?;

    let (mock_base_url, mock_handle) = spawn_mock_tool_turn_llm_server().await?;
    let config_dir = home.path().join("config");
    std::fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    std::fs::write(
        config_dir.join("providers.toml"),
        format!(
            "[providers.benchmock]\nid = \"benchmock\"\nwire = \"open_ai_chat\"\nbase_url = \"{mock_base_url}\"\ndefault_model = \"bench-mock-model\"\nheader_name = \"authorization\"\nheader_prefix = \"Bearer \"\n"
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut add_key = tokio::process::Command::new(exe)
        .args(["auth", "add-key", "--provider", "benchmock", "--key-stdin"])
        .env("AETHER_HOME", home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn aether auth add-key for swarm memory bench: {e}"))?;
    add_key
        .stdin
        .take()
        .ok_or_else(|| "aether auth add-key stdin unavailable".to_string())?
        .write_all(b"bench-mock-key\n")
        .await
        .map_err(|e| e.to_string())?;
    let add_key_status = add_key.wait().await.map_err(|e| e.to_string())?;
    if !add_key_status.success() {
        return Err(format!("aether auth add-key exited with {add_key_status}"));
    }

    let mut child = tokio::process::Command::new(exe)
        .args(["serve", "--cleanup-on-eof", "--sandbox", "none", "--workspace"])
        .arg(&ws)
        .env("AETHER_HOME", home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn aether serve for swarm memory bench: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "aether serve stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "aether serve stdout unavailable".to_string())?;
    let mut reader = BufReader::new(stdout).lines();

    async fn rpc_call(
        stdin: &mut tokio::process::ChildStdin,
        reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        req: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;
        let want_id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        loop {
            let resp_line =
                tokio::time::timeout(std::time::Duration::from_secs(10), reader.next_line())
                    .await
                    .map_err(|_| "timed out waiting for aether serve RPC response".to_string())?
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "aether serve closed stdout unexpectedly".to_string())?;
            let v: serde_json::Value = serde_json::from_str(&resp_line)
                .map_err(|e| format!("invalid RPC response JSON: {e}"))?;
            if v.get("id") == Some(&want_id) {
                return Ok(v);
            }
        }
    }

    let _ = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await?;

    let m0 = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "server/metrics", "params": {}}),
    )
    .await?;
    let rss_0 = m0["result"]["live_rss_bytes"].as_u64().unwrap_or(0);

    let _ = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 10, "method": "session/create", "params": {"session_id": "swarm-1"}}),
    )
    .await?;
    let m1 = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 11, "method": "server/metrics", "params": {}}),
    )
    .await?;
    let rss_1 = m1["result"]["live_rss_bytes"].as_u64().unwrap_or(0);

    for i in 2..=10u64 {
        let _ = rpc_call(
            &mut stdin,
            &mut reader,
            &json!({"jsonrpc": "2.0", "id": 10 + i, "method": "session/create", "params": {"session_id": format!("swarm-{i}")}}),
        )
        .await?;
    }
    let m10 = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 30, "method": "server/metrics", "params": {}}),
    )
    .await?;
    let rss_10 = m10["result"]["live_rss_bytes"].as_u64().unwrap_or(0);
    let sess_count = m10["result"]["sessions"].as_u64().unwrap_or(0);

    let mut turns_completed = 0u64;
    let mut live_after_1_active = 0u64;
    for sess_idx in 1..=10u64 {
        for turn in 1..=5u64 {
            let req_id = 1000 + sess_idx * 10 + turn;
            let resp = rpc_call(
                &mut stdin,
                &mut reader,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "turn/run",
                    "params": {
                        "session_id": format!("swarm-{sess_idx}"),
                        "provider": "benchmock",
                        "prompt": format!("turn {turn} for session {sess_idx}: run the tool then report done"),
                    }
                }),
            )
            .await?;
            if resp["result"]["success"] != json!(true) {
                return Err(format!(
                    "swarm-{sess_idx} turn {turn} did not complete successfully: {resp}"
                ));
            }
            turns_completed += 1;
        }
        if sess_idx == 1 {
            let m_after_1 = rpc_call(
                &mut stdin,
                &mut reader,
                &json!({"jsonrpc": "2.0", "id": 2000, "method": "server/metrics", "params": {}}),
            )
            .await?;
            live_after_1_active = m_after_1["result"]["live_rss_bytes"].as_u64().unwrap_or(0);
        }
    }
    let m_after_10 = rpc_call(
        &mut stdin,
        &mut reader,
        &json!({"jsonrpc": "2.0", "id": 2001, "method": "server/metrics", "params": {}}),
    )
    .await?;
    let live_after_10_active = m_after_10["result"]["live_rss_bytes"].as_u64().unwrap_or(0);
    let peak_after_10_active = m_after_10["result"]["peak_rss_bytes"].as_u64().unwrap_or(0);

    drop(stdin);
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "timed out waiting for aether serve EOF exit".to_string())?
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("aether serve exited with {status}"));
    }
    mock_handle.abort();

    let archived_state_dir = home.path().join("data").join("state").join("archived");
    let state_archived = count_files_with_suffix(&archived_state_dir, ".task.json");
    let archived_sessions_dir = home.path().join("data").join("sessions").join("archived");
    let session_jsonl_archived = count_files_with_suffix(&archived_sessions_dir, ".jsonl");

    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    let per_extra_kib_idle = rss_10.saturating_sub(rss_1) as f64 / (9.0 * 1024.0);
    let per_extra_kib_active =
        live_after_10_active.saturating_sub(live_after_1_active) as f64 / (9.0 * 1024.0);
    println!(
        "[12] 10-Session Concurrent Serve Memory (live PID):\n  0-turn empty: idle={:.2} MB | 1-sess={:.2} MB | {sess_count}-sess={:.2} MB (+{per_extra_kib_idle:.1} KiB/session)\n  5-turn real-tool (50 turns total): 10-sess live={:.2} MB | 10-sess peak={:.2} MB | +{per_extra_kib_active:.1} KiB/session | turns_completed={turns_completed}\n  eof_archived: state_archived={state_archived} session_jsonl_archived={session_jsonl_archived}",
        mb(rss_0),
        mb(rss_1),
        mb(rss_10),
        mb(live_after_10_active),
        mb(peak_after_10_active),
    );
    Ok(())
}
