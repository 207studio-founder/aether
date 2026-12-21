#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn mcp_tools_publishes_exec_status_records_for_wrap_claude_heartbeat() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let status = tempfile::tempdir().unwrap();
    let mut child = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_aether")))
        .args(["mcp-tools", "--workspace"])
        .arg(ws.path())
        .env("AETHER_HOME", home.path())
        .env("AETHER_EXEC_STATUS_DIR", status.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let cmd = "printf started; sleep 2; printf done";
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "exec", "arguments": { "cmd": cmd } }
    });
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#).unwrap();
    writeln!(stdin, "{call}").unwrap();
    stdin.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = None;
    while Instant::now() < deadline && seen.is_none() {
        seen = aether_supervisor::read_exec_statuses(status.path())
            .into_iter()
            .find(|r| r.last_output_unix_ms.is_some());
        std::thread::sleep(Duration::from_millis(50));
    }
    let rec = seen.expect("mcp-tools must publish an exec status record while the command runs");
    assert_eq!(rec.cmd_key, aether_exec::exec_cmd_key(cmd));
    assert_eq!(rec.phase, aether_exec::ExecPhase::Running);

    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut answered = false;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        line.clear();
        if v["id"] == 2 {
            assert!(v["result"].to_string().contains("done"), "{v}");
            answered = true;
            break;
        }
    }
    assert!(answered);
    drop(stdin);
    let status_code = child.wait().unwrap();
    assert!(status_code.success());
    assert!(aether_supervisor::read_exec_statuses(status.path()).is_empty());
}
