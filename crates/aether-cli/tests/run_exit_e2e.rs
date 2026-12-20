use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const EXIT_DEADLINE: Duration = Duration::from_secs(5);
const HOLD_OPEN_MAX: Duration = Duration::from_secs(30);
const CLOSE_WAIT_BEFORE_NEXT: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct Scripted {
    status: u16,
    body: String,
    hold_open: bool,
}

#[derive(Default)]
struct ServerState {
    bodies: Vec<String>,
    closed: Vec<bool>,
    closed_before_next: Vec<bool>,
}

struct MockServer {
    addr: SocketAddr,
    state: Arc<(Mutex<ServerState>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn start(script: Vec<Scripted>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new((Mutex::new(ServerState::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let next = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(script);
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        thread::spawn(move || {
            for conn in listener.incoming() {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = conn else { continue };
                let state = Arc::clone(&thread_state);
                let stop = Arc::clone(&thread_stop);
                let next = Arc::clone(&next);
                let script = Arc::clone(&script);
                thread::spawn(move || serve_conn(stream, &script, &next, &state, &stop));
            }
        });
        Self { addr, state, stop }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn snapshot(&self) -> (Vec<String>, Vec<bool>) {
        let guard = self.state.0.lock().unwrap();
        (guard.bodies.clone(), guard.closed_before_next.clone())
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
    }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(String::from_utf8_lossy(&buf[header_end..]).into_owned())
}

fn serve_conn(
    mut stream: TcpStream,
    script: &[Scripted],
    next: &AtomicUsize,
    state: &(Mutex<ServerState>, Condvar),
    stop: &AtomicBool,
) {
    let Some(body) = read_request(&mut stream) else {
        return;
    };
    if stop.load(Ordering::SeqCst) {
        return;
    }
    let idx = next.fetch_add(1, Ordering::SeqCst);
    let (lock, cvar) = state;
    {
        let mut guard = lock.lock().unwrap();
        if idx > 0 {
            let deadline = Instant::now() + CLOSE_WAIT_BEFORE_NEXT;
            while !guard.closed.get(idx - 1).copied().unwrap_or(true) {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                guard = cvar.wait_timeout(guard, left).unwrap().0;
            }
            let prev_closed = guard.closed.get(idx - 1).copied().unwrap_or(true);
            guard.closed_before_next.push(prev_closed);
        }
        guard.bodies.push(body);
        while guard.closed.len() <= idx {
            guard.closed.push(false);
        }
    }
    let Some(resp) = script.get(idx).cloned() else {
        let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        mark_closed(state, idx);
        return;
    };
    let head = if resp.status == 200 {
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n".to_string()
    } else {
        format!(
            "HTTP/1.1 {} Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            resp.status,
            resp.body.len()
        )
    };
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(resp.body.as_bytes());
    let _ = stream.flush();
    if resp.hold_open {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let held_until = Instant::now() + HOLD_OPEN_MAX;
        let mut sink = [0u8; 1024];
        while Instant::now() < held_until && !stop.load(Ordering::SeqCst) {
            match stream.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue
                }
                Err(_) => break,
            }
        }
    } else {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    mark_closed(state, idx);
}

fn mark_closed(state: &(Mutex<ServerState>, Condvar), idx: usize) {
    let (lock, cvar) = state;
    let mut guard = lock.lock().unwrap();
    while guard.closed.len() <= idx {
        guard.closed.push(false);
    }
    guard.closed[idx] = true;
    cvar.notify_all();
}

fn sse(frames: &[&str]) -> String {
    frames.iter().map(|f| format!("data: {f}\n\n")).collect()
}

fn text_completion(text: &str) -> String {
    let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":text}}]}).to_string();
    sse(&[
        &delta,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3}}"#,
        "[DONE]",
    ])
}

#[cfg(unix)]
fn tool_call_completion(cmd: &str) -> String {
    let args = serde_json::json!({ "cmd": cmd }).to_string();
    let call = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_e2e_1","type":"function","function":{"name":"exec","arguments":args}}]}}]}).to_string();
    sse(&[
        &call,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":5}}"#,
        "[DONE]",
    ])
}

fn ok(body: String) -> Scripted {
    Scripted {
        status: 200,
        body,
        hold_open: false,
    }
}

fn held(body: String) -> Scripted {
    Scripted {
        status: 200,
        body,
        hold_open: true,
    }
}

struct Harness {
    home: TempDir,
    workspace: TempDir,
}

fn aether_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_aether"))
}

fn base_command(home: &Path) -> Command {
    let mut cmd = Command::new(aether_bin());
    cmd.env("AETHER_HOME", home)
        .env("NO_COLOR", "1")
        .env_remove("AETHER_EFFORT_MODE");
    cmd
}

impl Harness {
    fn new(server: &MockServer) -> Self {
        let home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("providers.toml"),
            format!(
                "[providers.mock]\nid = \"mock\"\nwire = \"open_ai_chat\"\nbase_url = \"{}\"\ndefault_model = \"mock-model\"\nheader_name = \"authorization\"\nheader_prefix = \"Bearer \"\n",
                server.base_url()
            ),
        )
        .unwrap();
        let mut add = base_command(home.path())
            .args(["auth", "add-key", "--provider", "mock", "--key-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        add.stdin
            .take()
            .unwrap()
            .write_all(b"sk-mock-e2e-key\n")
            .unwrap();
        let out = add.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "add-key failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self { home, workspace }
    }

    fn run(&self, json: bool, prompt: &str) -> RunOutcome {
        self.run_with(json, prompt, &[])
    }

    fn run_with(&self, json: bool, prompt: &str, extra: &[&std::ffi::OsStr]) -> RunOutcome {
        let mut cmd = base_command(self.home.path());
        cmd.arg("run")
            .arg(prompt)
            .args(["--provider", "mock", "--max-turns", "4", "--sh-timeout", "10"])
            .arg("--workspace")
            .arg(self.workspace.path())
            .args(["--stream-idle-timeout", "120"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if json {
            cmd.arg("--json");
        }
        cmd.args(extra);
        run_bounded(cmd)
    }
}

struct RunOutcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

fn run_bounded(mut cmd: Command) -> RunOutcome {
    let started = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = out_pipe.read_to_string(&mut s);
        s
    });
    let err_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });
    let deadline = started + EXIT_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let elapsed = started.elapsed();
    let stdout = out_reader.join().unwrap();
    let stderr = err_reader.join().unwrap();
    let eof_elapsed = started.elapsed();
    let status = status.unwrap_or_else(|| {
        panic!(
            "aether did not exit within {EXIT_DEADLINE:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        )
    });
    assert!(
        eof_elapsed < EXIT_DEADLINE + Duration::from_secs(1),
        "stdout/stderr EOF lagged process exit: {eof_elapsed:?}\nstderr:\n{stderr}"
    );
    RunOutcome {
        code: status.code(),
        stdout,
        stderr,
        elapsed,
    }
}

fn assert_clean_success(out: &RunOutcome) {
    assert_eq!(
        out.code,
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        out.stdout,
        out.stderr
    );
    assert!(out.elapsed < EXIT_DEADLINE, "{:?}", out.elapsed);
}

fn json_final_text(out: &RunOutcome) -> String {
    let line = out
        .stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(line)
        .unwrap_or_else(|e| panic!("stdout is not a JSON summary ({e}): {}", out.stdout));
    v["final_text"].as_str().unwrap_or_default().to_string()
}

#[test]
fn run_text_mode_completion_exits_with_eof() {
    let server = MockServer::start(vec![ok(text_completion("hello-aether-text"))]);
    let h = Harness::new(&server);
    let out = h.run(false, "say hello");
    assert_clean_success(&out);
    assert!(out.stdout.contains("hello-aether-text"), "{}", out.stdout);
}

#[test]
fn run_json_mode_completion_exits_with_eof() {
    let server = MockServer::start(vec![ok(text_completion("hello-aether-json"))]);
    let h = Harness::new(&server);
    let out = h.run(true, "say hello");
    assert_clean_success(&out);
    assert_eq!(json_final_text(&out), "hello-aether-json");
}

#[test]
fn run_provider_error_exits_nonzero_without_hanging_in_both_modes() {
    for json in [false, true] {
        let server = MockServer::start(vec![Scripted {
            status: 400,
            body: r#"{"error":{"message":"mock bad request"}}"#.to_string(),
            hold_open: false,
        }]);
        let h = Harness::new(&server);
        let out = h.run(json, "trigger error");
        assert!(out.elapsed < EXIT_DEADLINE, "json={json} {:?}", out.elapsed);
        assert_ne!(out.code, Some(0), "json={json} stdout:\n{}", out.stdout);
        assert!(out.code.is_some(), "json={json} terminated by signal");
        assert!(
            out.stderr.contains("mock bad request"),
            "json={json} stderr:\n{}",
            out.stderr
        );
    }
}

#[test]
fn run_terminal_event_with_socket_held_open_exits_promptly_in_both_modes() {
    for json in [false, true] {
        let server = MockServer::start(vec![held(text_completion("held-open-done"))]);
        let h = Harness::new(&server);
        let out = h.run(json, "say done");
        assert_clean_success(&out);
        if json {
            assert_eq!(json_final_text(&out), "held-open-done");
        } else {
            assert!(out.stdout.contains("held-open-done"), "{}", out.stdout);
        }
    }
}

#[cfg(unix)]
#[test]
fn run_tool_execution_then_completion_closes_held_stream_and_exits_in_both_modes() {
    for json in [false, true] {
        let server = MockServer::start(vec![
            held(tool_call_completion("printf tool-e2e-ok")),
            ok(text_completion("tool-flow-finished")),
        ]);
        let h = Harness::new(&server);
        let out = h.run(json, "run the tool then finish");
        assert_clean_success(&out);
        if json {
            assert_eq!(json_final_text(&out), "tool-flow-finished");
        } else {
            assert!(out.stdout.contains("tool-flow-finished"), "{}", out.stdout);
        }
        let (bodies, closed_before_next) = server.snapshot();
        assert_eq!(bodies.len(), 2, "json={json} expected two provider requests");
        assert!(
            bodies[1].contains("tool-e2e-ok"),
            "json={json} tool output missing from follow-up request: {}",
            bodies[1]
        );
        assert_eq!(
            closed_before_next,
            vec![true],
            "json={json} completed provider stream was not closed before the next request"
        );
    }
}

#[test]
fn run_prints_one_capability_line_on_stderr_and_never_sends_it_to_the_model() {
    let server = MockServer::start(vec![ok(text_completion("cap-ok"))]);
    let h = Harness::new(&server);
    let refs = tempfile::tempdir().unwrap();
    let out = h.run_with(
        true,
        "say ok",
        &["--sandbox-policy".as_ref(), "read-only".as_ref(), "--read-root".as_ref(), refs.path().as_os_str()],
    );
    assert_clean_success(&out);
    let caps: Vec<&str> = out
        .stderr
        .lines()
        .filter(|l| l.starts_with("[aether] sandbox: "))
        .collect();
    assert_eq!(caps.len(), 1, "{}", out.stderr);
    let capability = caps[0].trim_start_matches("[aether] sandbox: ");
    assert!(capability.starts_with("read-only · "), "{capability}");
    assert!(capability.ends_with("read-roots=1"), "{capability}");
    assert!(!out.stdout.contains("sandbox:"), "{}", out.stdout);
    let (bodies, _) = server.snapshot();
    assert_eq!(bodies.len(), 1);
    assert!(!bodies[0].contains(capability), "capability line leaked into model context");
}

#[test]
fn run_rejects_unauthorized_read_root_before_contacting_provider() {
    let server = MockServer::start(Vec::new());
    let h = Harness::new(&server);
    let vault = h.home.path().join("data").join("vault");
    assert!(vault.is_dir());
    for root in [vault.as_os_str(), h.workspace.path().as_os_str()] {
        let out = h.run_with(true, "say ok", &["--read-root".as_ref(), root]);
        assert_eq!(out.code, Some(1), "stderr:\n{}", out.stderr);
        assert!(
            out.stderr.contains("external read root not authorized"),
            "{}",
            out.stderr
        );
    }
    let (bodies, _) = server.snapshot();
    assert!(bodies.is_empty(), "provider must not be contacted");
}

#[cfg(unix)]
#[test]
fn run_json_mode_emits_stderr_progress_and_heartbeat_while_keeping_stdout_pure_json() {
    let server = MockServer::start(vec![
        ok(tool_call_completion("sleep 0.35 && printf hb-ok")),
        ok(text_completion("hb-done")),
    ]);
    let h = Harness::new(&server);
    let mut cmd = base_command(h.home.path());
    cmd.env("AETHER_HEARTBEAT_MS", "100")
        .arg("run")
        .arg("wait briefly then answer")
        .args(["--provider", "mock", "--max-turns", "4", "--sh-timeout", "10", "--json"])
        .arg("--workspace")
        .arg(h.workspace.path())
        .args(["--stream-idle-timeout", "120"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = run_bounded(cmd);
    assert_clean_success(&out);
    assert_eq!(json_final_text(&out), "hb-done");
    assert_eq!(
        out.stdout.lines().filter(|l| !l.trim().is_empty()).count(),
        1,
        "stdout must stay a single pure JSON line: {}",
        out.stdout
    );
    assert!(
        out.stderr.contains("[aether] tool start exec"),
        "missing tool progress on stderr:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("[aether] heartbeat "),
        "missing periodic heartbeat on stderr:\n{}",
        out.stderr
    );
}

#[cfg(unix)]
#[test]
fn run_done_check_blocks_premature_exit_and_fails_nonzero_when_unmet() {
    let server = MockServer::start(vec![
        ok(text_completion("claimed done early")),
        ok(tool_call_completion("printf ok > verified.ok")),
        ok(text_completion("now actually verified")),
    ]);
    let h = Harness::new(&server);
    let out = h.run_with(
        true,
        "create verified.ok",
        &[
            "--done-check".as_ref(),
            "test -f verified.ok".as_ref(),
            "--done-check-max-retries".as_ref(),
            "3".as_ref(),
        ],
    );
    assert_clean_success(&out);
    assert_eq!(json_final_text(&out), "now actually verified");
    let summary: serde_json::Value =
        serde_json::from_str(out.stdout.trim()).expect("valid json summary");
    assert_eq!(summary["contract_intercepts"], 1);
    assert_eq!(summary["done_check_receipts"], 1);
    let (bodies, _) = server.snapshot();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[1].contains("[done-check failed"),
        "retry prompt missing failure delta: {}",
        bodies[1]
    );

    let server_fail = MockServer::start(vec![
        ok(text_completion("still missing")),
        ok(text_completion("still missing 2")),
    ]);
    let h_fail = Harness::new(&server_fail);
    let out_fail = h_fail.run_with(
        true,
        "never satisfy check",
        &[
            "--done-check".as_ref(),
            "test -f never_exists.ok".as_ref(),
            "--done-check-max-retries".as_ref(),
            "1".as_ref(),
        ],
    );
    assert_ne!(out_fail.code, Some(0), "must exit non-zero when done-check fails");
    assert!(
        out_fail.stderr.contains("done_check_failed"),
        "stderr:\n{}",
        out_fail.stderr
    );
}

#[cfg(unix)]
#[test]
fn run_exposes_note_cli_on_path_and_persists_working_ledger_across_runs() {
    let server = MockServer::start(vec![
        ok(tool_call_completion("note fact 'DISCOVERED_TOKEN_42' --cmd 'probe' && note show")),
        ok(text_completion("noted")),
    ]);
    let h = Harness::new(&server);
    let ledger = h.home.path().join("data/state/ledgers/custom/ledger.json");
    let out = h.run_with(
        true,
        "record a note",
        &["--ledger".as_ref(), ledger.as_os_str()],
    );
    assert_clean_success(&out);
    let (bodies, _) = server.snapshot();
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[1].contains("verified_facts:") && bodies[1].contains("DISCOVERED_TOKEN_42"),
        "note output missing from tool result: {}",
        bodies[1]
    );
    let saved = std::fs::read_to_string(&ledger).expect("ledger file must persist");
    assert!(saved.contains("DISCOVERED_TOKEN_42"), "{saved}");
}

#[cfg(unix)]
#[test]
fn run_exec_detach_after_and_bg_cli_decouple_long_commands() {
    let server = MockServer::start(vec![
        ok(tool_call_completion("sleep 1.4 && printf DETACH_DONE_77")),
        ok(tool_call_completion("id=$(bg list | awk '{print $1}' | head -n 1); bg wait \"$id\" --timeout 10")),
        ok(text_completion("detached-ok")),
    ]);
    let h = Harness::new(&server);
    let out = h.run_with(
        true,
        "run long command",
        &["--exec-detach-after".as_ref(), "1".as_ref()],
    );
    assert_clean_success(&out);
    assert_eq!(json_final_text(&out), "detached-ok");
    let (bodies, _) = server.snapshot();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[1].contains("[async job=j-") && bodies[1].contains("state=running"),
        "expected async ticket in turn 2 request: {}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("DETACH_DONE_77"),
        "expected folded completion in turn 3 request: {}",
        bodies[2]
    );
}

#[cfg(unix)]
#[test]
fn run_receipt_cache_reuses_supervisor_exit_0_receipt_on_unchanged_state() {
    let server1 = MockServer::start(vec![ok(text_completion("first-worker"))]);
    let h = Harness::new(&server1);
    let counter_file = h.home.path().join("data/state/check.count");
    let check_cmd = format!("printf x >> '{}'", counter_file.display());

    let out1 = h.run_with(
        true,
        "first pass",
        &[
            "--done-check".as_ref(),
            check_cmd.as_ref(),
            "--receipt-cache".as_ref(),
            "--sandbox".as_ref(),
            "none".as_ref(),
        ],
    );
    assert_clean_success(&out1);
    assert_eq!(std::fs::read_to_string(&counter_file).unwrap(), "x");

    let server2 = MockServer::start(vec![ok(text_completion("second-worker"))]);
    let cfg = h.home.path().join("config/providers.toml");
    std::fs::write(
        &cfg,
        format!(
            "[providers.mock]\nid = \"mock\"\nwire = \"open_ai_chat\"\nbase_url = \"{}\"\ndefault_model = \"mock-model\"\nheader_name = \"authorization\"\nheader_prefix = \"Bearer \"\n",
            server2.base_url()
        ),
    )
    .unwrap();
    let out2 = h.run_with(
        true,
        "second pass",
        &[
            "--done-check".as_ref(),
            check_cmd.as_ref(),
            "--receipt-cache".as_ref(),
            "--sandbox".as_ref(),
            "none".as_ref(),
        ],
    );
    assert_clean_success(&out2);
    assert_eq!(
        std::fs::read_to_string(&counter_file).unwrap(),
        "x",
        "second run on identical state_hash must reuse cached exit-0 receipt"
    );
}

#[cfg(unix)]
#[test]
fn run_routes_steps_across_providers_and_emits_unified_substrate_events() {
    let fast_server = MockServer::start(vec![
        ok(tool_call_completion("printf step1")),
        ok(tool_call_completion("printf step2")),
    ]);
    let strong_server = MockServer::start(vec![ok(text_completion("synthesized-strong"))]);
    let h = Harness::new(&strong_server);
    let cfg = h.home.path().join("config/providers.toml");
    std::fs::write(
        &cfg,
        format!(
            "[providers.mock]\nid = \"mock\"\nwire = \"open_ai_chat\"\nbase_url = \"{}\"\ndefault_model = \"mock-strong\"\nheader_name = \"authorization\"\nheader_prefix = \"Bearer \"\n\n[providers.fast]\nid = \"fast\"\nwire = \"open_ai_chat\"\nbase_url = \"{}\"\ndefault_model = \"fast-m\"\nheader_name = \"authorization\"\nheader_prefix = \"Bearer \"\n",
            strong_server.base_url(),
            fast_server.base_url()
        ),
    )
    .unwrap();
    let mut add = base_command(h.home.path())
        .args(["auth", "add-key", "--provider", "fast", "--key-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    add.stdin
        .take()
        .unwrap()
        .write_all(b"sk-fast-key\n")
        .unwrap();
    assert!(add.wait_with_output().unwrap().status.success());

    let ev_path = h.home.path().join("run.substrate.jsonl");
    let out = h.run_with(
        true,
        "orient then synthesize",
        &[
            "--reasoning-effort".as_ref(),
            "high".as_ref(),
            "--route-orient".as_ref(),
            "fast:fast-m:low".as_ref(),
            "--events".as_ref(),
            ev_path.as_os_str(),
        ],
    );
    assert_clean_success(&out);
    assert_eq!(json_final_text(&out), "synthesized-strong");
    let summary: serde_json::Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(summary["route_counts"]["fast:fast-m"], 2);
    assert_eq!(summary["route_counts"]["mock:mock-strong"], 1);
    assert_eq!(fast_server.snapshot().0.len(), 2);
    assert_eq!(strong_server.snapshot().0.len(), 1);

    let ev_raw = std::fs::read_to_string(&ev_path).unwrap();
    let events: Vec<String> = ev_raw
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["event"].as_str().unwrap().to_string())
        .collect();
    assert!(events.contains(&"session_start".to_string()), "{events:?}");
    assert!(events.contains(&"turn_usage".to_string()), "{events:?}");
    assert!(events.contains(&"tool_start".to_string()), "{events:?}");
    assert!(events.contains(&"tool_end".to_string()), "{events:?}");
    assert!(events.contains(&"session_end".to_string()), "{events:?}");
}
