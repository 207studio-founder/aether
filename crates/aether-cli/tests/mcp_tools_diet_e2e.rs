#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const ERRORS: [&str; 5] = [
    "error[E0599]: no method named `frobnicate` found for struct `Parser`",
    "test parser::rejects_bad_input ... FAILED",
    "thread 'parser::rejects_bad_input' panicked at src/parser.rs:40:9:",
    "assertion `left == right` failed",
    "error: test failed, to rerun pass `--lib`",
];

fn build_script() -> String {
    let mut script = String::from(
        "i=0\nwhile [ $i -lt 300 ]; do echo \"   Compiling dep_$i v0.1.$i (/ws/vendor/dep_$i)\"; i=$((i+1)); done\n",
    );
    script.push_str(&format!("echo '{}'\necho ' --> src/parser.rs:12:5'\n", ERRORS[0]));
    script.push_str("echo '     Running unittests src/lib.rs (target/debug/deps/demo-01)'\necho ''\necho 'running 400 tests'\n");
    script.push_str("i=0\nwhile [ $i -lt 400 ]; do echo \"test parser::case_${i}_error_path ... ok\"; i=$((i+1)); done\n");
    for line in &ERRORS[1..] {
        script.push_str(&format!("echo \"{}\"\n", line.replace('`', "\\`")));
    }
    script.push_str("exit 101\n");
    script
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
}

impl Server {
    fn start(ws: &std::path::Path, home: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aether"))
            .args(["mcp-tools", "--workspace"])
            .arg(ws)
            .env("AETHER_HOME", home)
            .env("AETHER_FOLD_MAX_CHARS", "16384")
            .env("AETHER_FOLD_MAX_LINES", "240")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let reader = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, reader }
    }

    fn call(&mut self, id: u64, cmd: &str) -> (String, bool) {
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "exec", "arguments": { "cmd": cmd } }
        });
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(self.reader.read_line(&mut line).unwrap() > 0, "server closed");
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            if v["id"] == id {
                let text = v["result"]["content"][0]["text"].as_str().unwrap().to_string();
                return (text, v["result"]["isError"].as_bool().unwrap());
            }
        }
    }

    fn finish(self) {
        let Server { mut child, stdin, .. } = self;
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}

fn header_log(text: &str) -> String {
    text.lines()
        .take(2)
        .find_map(|l| l.rsplit_once("full output at ").map(|(_, p)| p.trim_end_matches(']').to_string()))
        .unwrap_or_else(|| panic!("no overflow path in\n{text}"))
}

#[test]
fn mcp_tools_diets_noisy_builds_keeps_errors_and_collapses_only_identical_successful_reads() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("build.sh"), build_script()).unwrap();
    let rows: String = (0..400)
        .map(|i| format!("row_{}{}_payload {}\n", (b'a' + (i / 26) as u8) as char, (b'a' + (i % 26) as u8) as char, "z".repeat(i % 7)))
        .collect();
    std::fs::write(ws.path().join("big.txt"), &rows).unwrap();
    let raw_build = Command::new("sh")
        .arg("build.sh")
        .current_dir(ws.path())
        .output()
        .unwrap()
        .stdout;
    let mut server = Server::start(ws.path(), home.path());

    for id in [1, 2] {
        let (text, is_error) = server.call(id, "sh build.sh");
        assert!(is_error);
        assert!(text.starts_with("[exit=101, "), "{text}");
        for error in ERRORS {
            assert!(text.lines().any(|l| l == error), "call {id} missing {error:?} in\n{text}");
        }
        assert!(text.contains("progress lines folded"), "{text}");
        assert!(!text.contains("case_123_error_path"), "{text}");
        assert!(text.len() <= 16_384, "{}", text.len());
        assert!(text.lines().count() <= 240, "{}", text.lines().count());
        assert_eq!(std::fs::read(header_log(&text)).unwrap(), raw_build, "overflow log must hold the full raw output");
    }

    let (first, is_error) = server.call(3, "cat big.txt");
    assert!(!is_error);
    assert!(!first.starts_with("[unchanged"), "{first}");
    let first_log = header_log(&first);
    assert_eq!(std::fs::read_to_string(&first_log).unwrap(), rows);
    for id in [4, 5] {
        let (again, is_error) = server.call(id, "cat big.txt");
        assert!(!is_error);
        let lines: Vec<&str> = again.lines().collect();
        assert!(lines[0].starts_with("[unchanged: same read-only command, exit=0"), "{again}");
        assert!(lines[0].ends_with(&format!("full output at {first_log}]")), "{again}");
        let expected_lines = if id == 5 { 2 } else { 1 };
        assert_eq!(lines.len(), expected_lines, "{again}");
        assert_eq!(id == 5, again.contains("identical command and output seen 3+ times"), "{again}");
    }

    for id in [6, 7] {
        let (failing, is_error) = server.call(id, "cat big.txt && false");
        assert!(is_error);
        assert!(failing.starts_with("[exit=1, "), "{failing}");
        assert!(failing.contains("row_aa_payload"), "{failing}");
    }
    let (after_failure, _) = server.call(8, "cat big.txt");
    assert!(!after_failure.starts_with("[unchanged"), "{after_failure}");
    server.finish();
}
