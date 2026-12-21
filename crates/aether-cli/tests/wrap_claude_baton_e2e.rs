#![cfg(unix)]

use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const ORIGINAL: &str = "ORIGINAL_TASK_SENTINEL: fix the parser and make cargo test pass";

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn emit(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("printf '%s\\n' {}\n", quote(&e.to_string())))
        .collect()
}

fn usage(cache_read: u64) -> Value {
    json!({
        "input_tokens": 5,
        "cache_creation_input_tokens": 1000,
        "cache_read_input_tokens": cache_read,
        "output_tokens": 1
    })
}

fn start(id: &str, cache_read: u64) -> Value {
    json!({
        "type": "stream_event",
        "event": { "type": "message_start", "message": { "id": id, "usage": usage(cache_read) } },
        "parent_tool_use_id": null
    })
}

fn stop(reason: &str) -> Value {
    json!({
        "type": "stream_event",
        "event": { "type": "message_delta", "delta": { "stop_reason": reason }, "usage": { "output_tokens": 20 } },
        "parent_tool_use_id": null
    })
}

fn assistant(id: &str, blocks: Value, cache_read: u64) -> Value {
    json!({
        "type": "assistant",
        "message": { "id": id, "content": blocks, "usage": usage(cache_read) },
        "parent_tool_use_id": null
    })
}

fn tool_result(id: &str, text: &str, is_error: bool) -> Value {
    json!({
        "type": "user",
        "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error }
        ]},
        "parent_tool_use_id": null
    })
}

fn result(text: &str, cache_read: u64) -> Value {
    json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": text,
        "num_turns": 2,
        "total_cost_usd": 0.01,
        "usage": usage(cache_read)
    })
}

fn init() -> Value {
    json!({"type":"system","subtype":"init","mcp_servers":[{"name":"aether","status":"connected"}]})
}

fn finish(id: &str, cache_read: u64, text: &str) -> Vec<Value> {
    vec![
        start(id, cache_read),
        assistant(id, json!([{ "type": "text", "text": text }]), cache_read),
        stop("end_turn"),
        result(text, cache_read),
    ]
}

fn mock_script() -> String {
    let patch = "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: src/parser.rs\n@@\n-old\n+new\n*** End Patch\nEOF";
    let failure = "[exit=101, 900ms]\n   Compiling demo v0.1.0\nerror[E0425]: cannot find value `x` in this scope\nerror: could not compile `demo` (lib) due to 1 previous error";
    let boundary = vec![
        init(),
        start("m1", 184_000),
        assistant(
            "m1",
            json!([
                { "type": "text", "text": "LAST_NOTE_SENTINEL patching the parser, then re-running tests." },
                { "type": "tool_use", "id": "t1", "name": "mcp__aether__exec", "input": { "cmd": patch } },
                { "type": "tool_use", "id": "t2", "name": "mcp__aether__exec", "input": { "cmd": "cargo test -p demo" } }
            ]),
            184_000,
        ),
        stop("tool_use"),
        tool_result("t1", "Success. Updated the following files:\nM src/parser.rs", false),
        tool_result("t2", failure, true),
    ];
    let mut fresh = vec![init()];
    fresh.extend(finish("f1", 4_000, "FINISHED_AFTER_BATON"));
    let mut clean = vec![init()];
    clean.extend(finish("c1", 189_000, "CLEAN_FINISH"));
    format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\nprintf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
if [ \"$MOCK_MODE\" = clean ]; then\n{}exit 0\nfi\n\
case \"$prompt\" in\n*\"aether wrap-claude baton\"*) fresh=1 ;;\n*) fresh=0 ;;\nesac\n\
if [ \"$fresh\" = 1 ] && [ \"$MOCK_MODE\" != always ]; then\n{}exit 0\nfi\n\
{}\
if [ \"$MOCK_MODE\" = always ]; then\nsleep 2\n{}exit 0\nfi\n\
exec sleep 60\n",
        emit(&clean),
        emit(&fresh),
        emit(&boundary),
        emit(&finish("u1", 190_000, "DONE_UNARMED")),
    )
}

struct Fixture {
    _root: tempfile::TempDir,
    ws: PathBuf,
    bin_dir: PathBuf,
    log_dir: PathBuf,
    home: PathBuf,
}

fn git(ws: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(ws)
        .args(["-c", "user.email=e2e@example.com", "-c", "user.name=e2e", "-c", "commit.gpgsign=false"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("ws");
    let bin_dir = root.path().join("bin");
    let log_dir = root.path().join("log");
    let home = root.path().join("home");
    for dir in [&ws, &bin_dir, &log_dir, &home] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let claude = bin_dir.join("claude");
    std::fs::write(&claude, mock_script()).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(ws.join("tracked.txt"), "one\n").unwrap();
    git(&ws, &["init", "-q"]);
    git(&ws, &["add", "tracked.txt"]);
    git(&ws, &["commit", "-q", "-m", "initial commit for baton e2e"]);
    std::fs::write(ws.join("tracked.txt"), "one\ntwo\n").unwrap();
    std::fs::write(ws.join("new.txt"), "fresh\n").unwrap();
    Fixture {
        _root: root,
        ws,
        bin_dir,
        log_dir,
        home,
    }
}

fn run_wrap(fx: &Fixture, mode: &str, extra: &[&str]) -> (Output, Duration) {
    let path = format!("{}:{}", fx.bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aether"))
        .args(["wrap-claude", "-", "--workspace"])
        .arg(&fx.ws)
        .args(extra)
        .env("PATH", path)
        .env("AETHER_HOME", &fx.home)
        .env("MOCK_CLAUDE_LOG", &fx.log_dir)
        .env("MOCK_MODE", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(ORIGINAL.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    (output, started.elapsed())
}

fn prompts(fx: &Fixture) -> Vec<String> {
    let mut found = Vec::new();
    for n in 0.. {
        match std::fs::read_to_string(fx.log_dir.join(format!("prompt-{n}.txt"))) {
            Ok(text) => found.push(text),
            Err(_) => break,
        }
    }
    found
}

fn baton_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.contains("] baton ")).collect()
}

#[test]
fn wrap_claude_batons_at_a_clean_tool_boundary_and_finishes_in_a_fresh_session() {
    let fx = fixture();
    let (out, elapsed) = run_wrap(&fx, "boundary", &["--baton-threshold", "180000"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(elapsed < Duration::from_secs(40), "{elapsed:?}");
    assert_eq!(stdout.trim(), "FINISHED_AFTER_BATON");
    assert_eq!(baton_lines(&stderr), vec!["[aether wrap-claude] baton #1 ctx=185k -> fresh session"]);
    assert!(stderr.contains("[aether wrap-claude] batons=1 sessions=2 total in="), "{stderr}");
    assert!(!stderr.contains("advisory:"), "{stderr}");
    let sent = prompts(&fx);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0], ORIGINAL);
    let capsule = &sent[1];
    assert!(capsule.starts_with("[aether wrap-claude baton #1] The previous Claude session reached ctx=185005 tokens"), "{capsule}");
    assert!(capsule.contains("## WORKING LEDGER (persistent)"), "{capsule}");
    for needle in [
        &format!("## ORIGINAL TASK\n{ORIGINAL}\n"),
        "## WORKSPACE (git)\n$ git status --short\n",
        " M tracked.txt",
        "?? new.txt",
        "$ git diff --stat\n",
        "tracked.txt | 1 +",
        "initial commit for baton e2e",
        "## FILES EDITED VIA EXEC PATCHES\n- src/parser.rs\n",
        "- [exit=101] cargo test -p demo\n",
        "$ cargo test -p demo  [exit=101]\nerror[E0425]: cannot find value `x` in this scope\n",
        "## LAST ASSISTANT NOTE\nLAST_NOTE_SENTINEL patching the parser",
    ] {
        assert!(capsule.contains(needle), "missing {needle:?} in\n{capsule}");
    }
    assert!(capsule.len() < 8_000, "{}", capsule.len());
}

#[test]
fn wrap_claude_does_not_baton_when_the_first_session_finishes_cleanly() {
    let fx = fixture();
    let (out, _) = run_wrap(&fx, "clean", &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(stdout.trim(), "CLEAN_FINISH");
    assert!(baton_lines(&stderr).is_empty(), "{stderr}");
    assert!(!stderr.contains("batons="), "{stderr}");
    assert_eq!(prompts(&fx), vec![ORIGINAL.to_string()]);
}

#[test]
fn wrap_claude_baton_count_is_bounded_by_baton_max_and_can_be_disabled() {
    let fx = fixture();
    let (out, _) = run_wrap(&fx, "always", &["--baton-threshold", "180000", "--baton-max", "1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "DONE_UNARMED");
    assert_eq!(baton_lines(&stderr), vec!["[aether wrap-claude] baton 1/1 ctx=185k -> fresh session"]);
    assert!(!stderr.contains("advisory:"), "{stderr}");
    assert_eq!(prompts(&fx).len(), 2);

    let fx = fixture();
    let (out, _) = run_wrap(&fx, "always", &["--baton-threshold", "0"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "DONE_UNARMED");
    assert!(baton_lines(&stderr).is_empty(), "{stderr}");
    assert_eq!(prompts(&fx), vec![ORIGINAL.to_string()]);
}

#[test]
fn wrap_claude_supports_unlimited_batons_past_two_and_passes_persistent_note_ledger() {
    let fx = fixture();
    let ledger = fx._root.path().join("persistent.ledger.json");
    let status = Command::new(env!("CARGO_BIN_EXE_aether"))
        .args([
            "note",
            "--ledger",
            ledger.to_str().unwrap(),
            "fact",
            "LEDGER_SURVIVED_BATON",
            "--hash",
            "1234567890ab",
        ])
        .status()
        .unwrap();
    assert!(status.success());

    let three_batons = format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\nprintf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
if [ \"$n\" = 3 ]; then\n{}exit 0\nfi\nprintf '%s\\n' \"step-$n\" >> tracked.txt\n{}\nexec sleep 60\n",
        emit(&[
            init(),
            start("done", 4_000),
            assistant("done", json!([{ "type": "text", "text": "AFTER_THREE_BATONS" }]), 4_000),
            stop("end_turn"),
            result("AFTER_THREE_BATONS", 4_000),
        ]),
        emit(&[
            init(),
            start("b", 70_000),
            assistant(
                "b",
                json!([{ "type": "tool_use", "id": "tb1", "name": "mcp__aether__exec", "input": { "cmd": "echo ok" } }]),
                70_000,
            ),
            stop("tool_use"),
            tool_result("tb1", "ok", false),
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, three_batons).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, _) = run_wrap(
        &fx,
        "unlimited",
        &["--baton-threshold", "65000", "--ledger", ledger.to_str().unwrap()],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "AFTER_THREE_BATONS");
    assert_eq!(baton_lines(&stderr).len(), 3, "{stderr}");
    assert!(stderr.contains("baton #3 ctx=71k -> fresh session"), "{stderr}");
    let sent = prompts(&fx);
    assert_eq!(sent.len(), 4);
    assert!(sent[3].contains("LEDGER_SURVIVED_BATON"), "{}", sent[3]);
    assert!(ledger.exists(), "persistent ledger must never be wiped");
}

#[test]
fn wrap_claude_fails_over_account_pool_on_429_and_emits_substrate_events() {
    let fx = fixture();
    let acct_a = fx._root.path().join("claude-acct-a");
    let acct_b = fx._root.path().join("claude-acct-b");
    let sub_events = fx._root.path().join("wrap.substrate.jsonl");
    let seen_dirs = fx._root.path().join("seen_dirs.txt");
    let script = format!(
        "#!/bin/sh\nprompt=$(cat)\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" >> '{}'\nn=$(wc -l < '{}' | tr -d ' ')\n\
if [ \"$n\" = 1 ]; then\n{}\necho 'HTTP 429 rate limit exceeded' >&2\nexit 1\nfi\n{}\nexit 0\n",
        seen_dirs.display(),
        seen_dirs.display(),
        emit(&[
            init(),
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "api_error_status": 429,
                "result": "rate limit exceeded"
            }),
        ]),
        emit(&[
            init(),
            start("ok1", 2_000),
            assistant("ok1", json!([{ "type": "text", "text": "FAILOVER_OK" }]), 2_000),
            stop("end_turn"),
            result("FAILOVER_OK", 2_000),
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, _) = run_wrap(
        &fx,
        "failover",
        &[
            "--claude-account-dir",
            acct_a.to_str().unwrap(),
            "--claude-account-dir",
            acct_b.to_str().unwrap(),
            "--substrate-events",
            sub_events.to_str().unwrap(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "FAILOVER_OK");
    assert!(stderr.contains("account rate-limited"), "{stderr}");

    let used: Vec<String> = std::fs::read_to_string(&seen_dirs)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(used.len(), 2, "{used:?}");
    assert_ne!(used[0], used[1], "failover must rotate to distinct account dir");

    let ev_raw = std::fs::read_to_string(&sub_events).unwrap();
    let events: Vec<String> = ev_raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].as_str().unwrap().to_string())
        .collect();
    assert!(events.contains(&"session_start".to_string()), "{events:?}");
    assert!(events.contains(&"account_failover".to_string()), "{events:?}");
    assert!(events.contains(&"session_end".to_string()), "{events:?}");
}

#[test]
fn wrap_claude_done_check_blocks_premature_exit_and_fails_nonzero_if_unmet() {
    let fx = fixture();
    let script = format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\nprintf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
if [ \"$MOCK_MODE\" = fix_on_retry ] && [ \"$n\" = 1 ]; then\n  printf ok > done.marker\nfi\n\
{}\nexit 0\n",
        emit(&[
            init(),
            start("d1", 2_000),
            assistant("d1", json!([{ "type": "text", "text": "WRAP_DONE" }]), 2_000),
            stop("end_turn"),
            result("WRAP_DONE", 2_000),
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, _) = run_wrap(
        &fx,
        "fix_on_retry",
        &["--done-check", "test -f done.marker", "--done-check-max-retries", "2"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("done-check retry 1/2"), "{stderr}");
    assert!(stderr.contains("done-check pass (1 checks"), "{stderr}");
    let sent = prompts(&fx);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("[done-check failed"), "{}", sent[1]);

    let fx2 = fixture();
    let claude2 = fx2.bin_dir.join("claude");
    std::fs::copy(&claude, &claude2).unwrap();
    let (out2, _) = run_wrap(
        &fx2,
        "never_fix",
        &["--done-check", "test -f never.marker", "--done-check-max-retries", "1"],
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(!out2.status.success(), "must fail non-zero when check unmet");
    assert!(stderr2.contains("done_check_failed"), "{stderr2}");
}

#[test]
fn wrap_claude_default_threshold_zero_does_not_cut_at_high_token_counts() {
    let fx = fixture();
    let (out, _) = run_wrap(&fx, "always", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "DONE_UNARMED");
    assert!(baton_lines(&stderr).is_empty(), "{stderr}");
    assert!(!stderr.contains("advisory:"), "{stderr}");
    assert_eq!(prompts(&fx), vec![ORIGINAL.to_string()]);
}

#[test]
fn wrap_claude_handoffs_on_runtime_limit_and_aborts_when_stalled() {
    let fx = fixture();
    let recover_script = format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\nprintf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
if [ \"$n\" = 0 ]; then\n  printf 'progress\\n' >> tracked.txt\n{}\nexit 1\nfi\n{}\nexit 0\n",
        emit(&[
            init(),
            start("m1", 210_000),
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "result": "prompt is too long: context_window_exceeded"
            }),
        ]),
        emit(&[
            init(),
            start("m2", 5_000),
            assistant("m2", json!([{ "type": "text", "text": "RECOVERED_AFTER_OVERFLOW" }]), 5_000),
            stop("end_turn"),
            result("RECOVERED_AFTER_OVERFLOW", 5_000),
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, recover_script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, _) = run_wrap(&fx, "overflow_recover", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "RECOVERED_AFTER_OVERFLOW");
    assert!(stderr.contains("context_window_exceeded"), "{stderr}");
    assert_eq!(prompts(&fx).len(), 2);

    let fx_stall = fixture();
    let stall_script = format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\nprintf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
{}\nexit 1\n",
        emit(&[
            init(),
            start("s1", 210_000),
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "result": "context_window_exceeded"
            }),
        ])
    );
    let claude_stall = fx_stall.bin_dir.join("claude");
    std::fs::write(&claude_stall, stall_script).unwrap();
    std::fs::set_permissions(&claude_stall, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out_stall, _) = run_wrap(&fx_stall, "overflow_stall", &[]);
    let stderr_stall = String::from_utf8_lossy(&out_stall.stderr);
    assert!(!out_stall.status.success(), "stalled handoffs must abort non-zero: {stderr_stall}");
    assert!(stderr_stall.contains("wrap_claude_stalled"), "{stderr_stall}");
    assert_eq!(prompts(&fx_stall).len(), 2);
}

#[test]
fn wrap_claude_isolates_default_ledgers_per_run() {
    let fx = fixture();
    let (out1, _) = run_wrap(&fx, "clean", &[]);
    assert!(out1.status.success(), "{}", String::from_utf8_lossy(&out1.stderr));
    let (out2, _) = run_wrap(&fx, "clean", &[]);
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));

    let runs_dir = fx.home.join("state").join("ledgers").join("runs");
    let count = std::fs::read_dir(&runs_dir)
        .map(|rd| rd.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert!(count <= 2, "runs_dir={runs_dir:?} count={count}");
    let shared_ws_ledgers = fx.home.join("state").join("ledgers");
    if let Ok(entries) = std::fs::read_dir(&shared_ws_ledgers) {
        for entry in entries.flatten() {
            assert!(
                entry.path().is_dir(),
                "default wrap-claude runs must not write shared workspace ledger file {:?}",
                entry.path()
            );
        }
    }
}

#[test]
fn wrap_claude_done_check_persists_session_for_resume_and_respects_explicit_no_persistence() {
    let fx = fixture();
    let args_log = fx._root.path().join("args.log");
    let persisted_file = fx._root.path().join("persisted.sid");
    let result_with_sid = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "session_id": "sess-real-1",
        "result": "WRAP_DONE",
        "num_turns": 1,
        "total_cost_usd": 0.01,
        "usage": usage(2_000)
    });
    let script = format!(
        "#!/bin/sh\nprompt=$(cat)\nn=$(ls \"$MOCK_CLAUDE_LOG\" | wc -l | tr -d ' ')\n\
printf '%s' \"$prompt\" > \"$MOCK_CLAUDE_LOG/prompt-$n.txt\"\n\
has_no_persist=0\nresume_sid=''\nprev=''\n\
for arg in \"$@\"; do\n\
  if [ \"$arg\" = '--no-session-persistence' ]; then has_no_persist=1; fi\n\
  if [ \"$prev\" = '--resume' ]; then resume_sid=\"$arg\"; fi\n\
  prev=\"$arg\"\n\
done\n\
printf 'no_persist=%s resume=%s\\n' \"$has_no_persist\" \"$resume_sid\" >> '{}'\n\
if [ -n \"$resume_sid\" ]; then\n\
  if [ ! -f '{}' ] || [ \"$(cat '{}')\" != \"$resume_sid\" ]; then\n\
    echo \"No conversation found with session ID: $resume_sid\" >&2\n\
    exit 1\n\
  fi\n\
elif [ \"$has_no_persist\" = 0 ]; then\n\
  printf 'sess-real-1' > '{}'\n\
fi\n\
if [ \"$n\" = 1 ]; then\n\
  printf ok > done.marker\n\
fi\n\
{}\nexit 0\n",
        args_log.display(),
        persisted_file.display(),
        persisted_file.display(),
        persisted_file.display(),
        emit(&[
            init(),
            start("r1", 2_000),
            assistant("r1", json!([{ "type": "text", "text": "WRAP_DONE" }]), 2_000),
            stop("end_turn"),
            result_with_sid,
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out, _) = run_wrap(
        &fx,
        "persist_resume",
        &["--done-check", "test -f done.marker", "--done-check-max-retries", "2"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let logged = std::fs::read_to_string(&args_log).unwrap();
    let arg_lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        arg_lines,
        vec!["no_persist=0 resume=", "no_persist=0 resume=sess-real-1"],
        "{logged}"
    );

    let fx_ephem = fixture();
    let args_log2 = fx_ephem._root.path().join("args2.log");
    let persisted2 = fx_ephem._root.path().join("persisted2.sid");
    let ledger = fx_ephem._root.path().join("ephem.ledger.json");
    let note_ok = Command::new(env!("CARGO_BIN_EXE_aether"))
        .args([
            "note",
            "--ledger",
            ledger.to_str().unwrap(),
            "fact",
            "EPHEM_LEDGER_FACT",
        ])
        .status()
        .unwrap()
        .success();
    assert!(note_ok);
    let script2 = std::fs::read_to_string(&claude)
        .unwrap()
        .replace(&args_log.display().to_string(), &args_log2.display().to_string())
        .replace(
            &persisted_file.display().to_string(),
            &persisted2.display().to_string(),
        );
    let claude2 = fx_ephem.bin_dir.join("claude");
    std::fs::write(&claude2, script2).unwrap();
    std::fs::set_permissions(&claude2, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (out2, _) = run_wrap(
        &fx_ephem,
        "ephem_retry",
        &[
            "--done-check",
            "test -f done.marker",
            "--done-check-max-retries",
            "2",
            "--ledger",
            ledger.to_str().unwrap(),
            "--",
            "--no-session-persistence",
        ],
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "{stderr2}");
    let logged2 = std::fs::read_to_string(&args_log2).unwrap();
    let arg_lines2: Vec<&str> = logged2.lines().collect();
    assert_eq!(
        arg_lines2,
        vec!["no_persist=1 resume=", "no_persist=1 resume="],
        "{logged2}"
    );
    let sent2 = prompts(&fx_ephem);
    assert_eq!(sent2.len(), 2);
    assert!(sent2[1].contains("[done-check failed"), "{}", sent2[1]);
    assert!(sent2[1].contains("EPHEM_LEDGER_FACT"), "{}", sent2[1]);
    assert!(sent2[1].contains(ORIGINAL), "{}", sent2[1]);
}

#[test]
fn wrap_claude_fails_over_on_403_billing_and_401_auth_and_quarantines_dead_accounts() {
    let fx = fixture();
    let acct_a = fx._root.path().join("claude-acct-a");
    let acct_b = fx._root.path().join("claude-acct-b");
    let acct_c = fx._root.path().join("claude-acct-c");
    let sub_events = fx._root.path().join("wrap.auth.substrate.jsonl");
    let seen_dirs = fx._root.path().join("seen_auth_dirs.txt");

    let script = format!(
        "#!/bin/sh\nprompt=$(cat)\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" >> '{}'\nn=$(wc -l < '{}' | tr -d ' ')\n\
if [ \"$n\" = 1 ]; then\n{}\necho 'API Error: 403 Your organization plan has ended (past due)' >&2\nexit 1\nfi\n\
if [ \"$n\" = 2 ]; then\n{}\necho 'API Error: 401 invalid_grant authentication_error' >&2\nexit 1\nfi\n\
{}\nexit 0\n",
        seen_dirs.display(),
        seen_dirs.display(),
        emit(&[
            init(),
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "api_error_status": 403,
                "result": "Your organization's plan has ended"
            }),
        ]),
        emit(&[
            init(),
            json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "api_error_status": 401,
                "result": "OAuth token invalid_grant"
            }),
        ]),
        emit(&[
            init(),
            start("okc", 2_000),
            assistant("okc", json!([{ "type": "text", "text": "HEALTHY_ACCT_OK" }]), 2_000),
            stop("end_turn"),
            result("HEALTHY_ACCT_OK", 2_000),
        ])
    );
    let claude = fx.bin_dir.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

    let args = [
        "--claude-account-dir",
        acct_a.to_str().unwrap(),
        "--claude-account-dir",
        acct_b.to_str().unwrap(),
        "--claude-account-dir",
        acct_c.to_str().unwrap(),
        "--substrate-events",
        sub_events.to_str().unwrap(),
    ];
    let (out, _) = run_wrap(&fx, "auth_billing", &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "HEALTHY_ACCT_OK");
    assert!(stderr.contains("account auth/billing failed"), "{stderr}");
    assert!(stderr.contains("cooldown=3600s"), "{stderr}");

    let used: Vec<String> = std::fs::read_to_string(&seen_dirs)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(used.len(), 3, "{used:?}");
    assert_ne!(used[0], used[1], "{used:?}");
    assert_ne!(used[1], used[2], "{used:?}");
    assert_ne!(used[0], used[2], "{used:?}");

    let ev_raw = std::fs::read_to_string(&sub_events).unwrap();
    let failover_reasons: Vec<String> = ev_raw
        .lines()
        .filter_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            (v["event"].as_str() == Some("account_failover"))
                .then(|| v["reason"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    assert_eq!(
        failover_reasons,
        vec!["auth_or_billing".to_string(), "auth_or_billing".to_string()],
        "{ev_raw}"
    );

    let (out2, _) = run_wrap(&fx, "auth_billing", &args);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(out2.status.success(), "{stderr2}");
    let used2: Vec<String> = std::fs::read_to_string(&seen_dirs)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(used2.len(), 4, "second run must skip quarantined 403/401 accounts: {used2:?}");
    assert_eq!(
        used2[3], used[2],
        "second run must pick the sole remaining healthy account immediately: {used2:?}"
    );
}
