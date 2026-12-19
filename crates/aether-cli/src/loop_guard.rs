use aether_core::{ToolCall, ToolResult};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopKind {
    DirectRepeat,
    PingPong,
    RepeatedError,
}

impl LoopKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DirectRepeat => "direct_repeat",
            Self::PingPong => "ping_pong",
            Self::RepeatedError => "repeated_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopDecision {
    Continue,
    FallbackNudge {
        kind: LoopKind,
        summary: String,
        instruction: String,
    },
    Abort {
        kind: LoopKind,
        summary: String,
    },
}

#[derive(Debug, Clone)]
struct StepFingerprint {
    call_sig: String,
    tool_names: Vec<String>,
}

pub struct LoopGuard {
    history: VecDeque<StepFingerprint>,
    tool_error_streaks: HashMap<String, (String, usize)>,
    nudges_sent: usize,
    max_nudges: usize,
    repeat_threshold: usize,
}

impl Default for LoopGuard {
    fn default() -> Self {
        Self::new(3, 1)
    }
}

impl LoopGuard {
    pub fn new(repeat_threshold: usize, max_nudges: usize) -> Self {
        Self {
            history: VecDeque::with_capacity(12),
            tool_error_streaks: HashMap::new(),
            nudges_sent: 0,
            max_nudges,
            repeat_threshold: repeat_threshold.max(2),
        }
    }

    pub fn reset(&mut self) {
        self.history.clear();
        self.tool_error_streaks.clear();
        self.nudges_sent = 0;
    }

    pub fn record_step(&mut self, calls: &[ToolCall], results: &[ToolResult]) -> LoopDecision {
        if self.history.len() >= 12 {
            self.history.pop_front();
        }
        let tool_names: Vec<String> = calls.iter().map(|tc| tc.name.clone()).collect();
        let call_sig = build_call_signature(calls);
        self.history.push_back(StepFingerprint {
            call_sig,
            tool_names,
        });

        for r in results {
            if !r.is_error {
                self.tool_error_streaks.remove(&r.name);
            } else {
                let err_key = normalize_error(&r.output);
                match self.tool_error_streaks.get_mut(&r.name) {
                    Some((prev_key, count)) if *prev_key == err_key => {
                        *count += 1;
                    }
                    _ => {
                        self.tool_error_streaks.insert(r.name.clone(), (err_key, 1));
                    }
                }
            }
        }

        let detected = self.detect_loop();
        let Some((kind, summary)) = detected else {
            return LoopDecision::Continue;
        };

        if self.nudges_sent < self.max_nudges {
            self.nudges_sent += 1;
            self.history.clear();
            self.tool_error_streaks.clear();
            let instruction = format!(
                "[loop guard fallback] {summary}. Do not repeat the same tool call or premise. Inspect the real cause, switch to a genuinely different approach, or stop and explain the exact blocker."
            );
            LoopDecision::FallbackNudge {
                kind,
                summary,
                instruction,
            }
        } else {
            LoopDecision::Abort { kind, summary }
        }
    }

    fn detect_loop(&self) -> Option<(LoopKind, String)> {
        let len = self.history.len();
        if len >= self.repeat_threshold {
            let tail_start = len - self.repeat_threshold;
            let first = &self.history[tail_start];
            if self
                .history
                .range(tail_start..)
                .all(|fp| fp.call_sig == first.call_sig)
            {
                let tools = first.tool_names.join(", ");
                return Some((
                    LoopKind::DirectRepeat,
                    format!(
                        "identical tool call [{tools}] repeated {} times",
                        self.repeat_threshold
                    ),
                ));
            }
        }

        if len >= 4 {
            let a1 = &self.history[len - 4];
            let b1 = &self.history[len - 3];
            let a2 = &self.history[len - 2];
            let b2 = &self.history[len - 1];
            if a1.call_sig == a2.call_sig
                && b1.call_sig == b2.call_sig
                && a1.call_sig != b1.call_sig
            {
                let pair_a = a1.tool_names.join("+");
                let pair_b = b1.tool_names.join("+");
                return Some((
                    LoopKind::PingPong,
                    format!("alternating ping-pong loop between [{pair_a}] and [{pair_b}]"),
                ));
            }
        }

        let mut repeated: Vec<(&str, usize)> = self
            .tool_error_streaks
            .iter()
            .filter_map(|(tool, (_, count))| {
                (*count >= self.repeat_threshold).then_some((tool.as_str(), *count))
            })
            .collect();
        repeated.sort_by_key(|(tool, _)| *tool);
        if let Some((tool, count)) = repeated.into_iter().next() {
            return Some((
                LoopKind::RepeatedError,
                format!("tool [{tool}] failed with the same error {count} times"),
            ));
        }

        None
    }
}

fn build_call_signature(calls: &[ToolCall]) -> String {
    calls
        .iter()
        .map(|tc| format!("{}:{}", tc.name, canonical_json(&tc.arguments)))
        .collect::<Vec<_>>()
        .join("|")
}

fn canonical_json(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => v.to_string(),
        Value::Array(items) => {
            let inner = items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{inner}]")
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let inner = sorted
                .into_iter()
                .map(|(k, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()),
                        canonical_json(val)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{inner}}}")
        }
    }
}

const STALE_REPEAT_THRESHOLD: usize = 3;

#[derive(Debug, Default)]
pub struct StaleRepeat {
    last: Option<(String, String)>,
    streak: usize,
}

impl StaleRepeat {
    pub fn observe(&mut self, call_sig: &str, output: &str) -> bool {
        let normalized = strip_exit_timing(output);
        let same = matches!(
            &self.last,
            Some((sig, out)) if sig == call_sig && *out == normalized
        );
        if same {
            self.streak += 1;
        } else {
            self.last = Some((call_sig.to_string(), normalized));
            self.streak = 1;
        }
        self.streak >= STALE_REPEAT_THRESHOLD
    }
}

pub fn call_signature(name: &str, arguments: &Value) -> String {
    format!("{name}:{}", canonical_json(arguments))
}

fn strip_exit_timing(output: &str) -> String {
    let Some(rest) = output.strip_prefix("[exit=") else {
        return output.to_string();
    };
    let Some(close) = rest.find(']') else {
        return output.to_string();
    };
    let (header, tail) = rest.split_at(close);
    let trimmed = match header.rfind(", ") {
        Some(pos) if is_millis(&header[pos + 2..]) => &header[..pos],
        _ => header,
    };
    format!("[exit={trimmed}{tail}")
}

fn is_millis(text: &str) -> bool {
    text.strip_suffix("ms")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn normalize_error(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
        if out.chars().count() >= 512 {
            break;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tc(id: &str, name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    fn tr(id: &str, name: &str, output: &str, is_error: bool) -> ToolResult {
        ToolResult {
            tool_call_id: id.into(),
            name: name.into(),
            output: output.into(),
            is_error,
        }
    }

    #[test]
    fn stale_repeat_fires_from_third_identical_observation() {
        let mut stale = StaleRepeat::default();
        let sig = call_signature("exec", &json!({"cmd": "make", "cwd": "."}));
        assert!(!stale.observe(&sig, "[exit=1, 5ms]\nboom"));
        assert!(!stale.observe(&sig, "[exit=1, 5ms]\nboom"));
        assert!(stale.observe(&sig, "[exit=1, 5ms]\nboom"));
        assert!(stale.observe(&sig, "[exit=1, 5ms]\nboom"));
    }

    #[test]
    fn stale_repeat_resets_on_changed_output_or_call() {
        let mut stale = StaleRepeat::default();
        let sig = call_signature("exec", &json!({"cmd": "tail log"}));
        assert!(!stale.observe(&sig, "a"));
        assert!(!stale.observe(&sig, "a"));
        assert!(!stale.observe(&sig, "b"));
        assert!(!stale.observe(&sig, "b"));
        assert!(stale.observe(&sig, "b"));
        let other = call_signature("exec", &json!({"cmd": "ls"}));
        assert!(!stale.observe(&other, "b"));
        assert!(!stale.observe(&sig, "b"));
    }

    #[test]
    fn stale_repeat_ignores_exit_header_millis_only() {
        let mut stale = StaleRepeat::default();
        let sig = "exec:{}";
        assert!(!stale.observe(sig, "[exit=0, 123ms]"));
        assert!(!stale.observe(sig, "[exit=0, 456ms]"));
        assert!(stale.observe(sig, "[exit=0, 9ms]"));
        let mut other = StaleRepeat::default();
        assert!(!other.observe(sig, "[exit=0, 1ms]\nok"));
        assert!(!other.observe(sig, "[exit=2, 1ms]\nok"));
        assert!(!other.observe(sig, "[exit=2, 1ms]\nok"));
        assert!(other.observe(sig, "[exit=2, 7ms]\nok"));
        assert_eq!(strip_exit_timing("plain 12ms"), "plain 12ms");
        assert_eq!(strip_exit_timing("[exit=0, 12ms]\nx"), "[exit=0]\nx");
        assert_eq!(strip_exit_timing("[exit=0"), "[exit=0");
    }

    #[test]
    fn stale_repeat_signature_is_key_order_independent() {
        let a = call_signature("exec", &json!({"cmd": "x", "cwd": "/w"}));
        let b = call_signature("exec", &json!({"cwd": "/w", "cmd": "x"}));
        assert_eq!(a, b);
    }

    #[test]
    fn direct_repeat_nudges_first_then_aborts_on_second_repeat() {
        let mut guard = LoopGuard::default();
        let c = [tc("1", "sh", json!({"cmd": "cargo check"}))];
        let r = [tr("1", "sh", "ok", false)];

        assert_eq!(guard.record_step(&c, &r), LoopDecision::Continue);
        assert_eq!(guard.record_step(&c, &r), LoopDecision::Continue);
        match guard.record_step(&c, &r) {
            LoopDecision::FallbackNudge {
                kind,
                instruction,
                ..
            } => {
                assert_eq!(kind, LoopKind::DirectRepeat);
                assert!(instruction.starts_with("[loop guard fallback]"));
            }
            other => panic!("expected FallbackNudge, got {other:?}"),
        }

        let diff = [tc("2", "read_file", json!({"path": "src/main.rs"}))];
        let diff_r = [tr("2", "read_file", "fn main() {}", false)];
        assert_eq!(guard.record_step(&diff, &diff_r), LoopDecision::Continue);

        assert_eq!(guard.record_step(&c, &r), LoopDecision::Continue);
        assert_eq!(guard.record_step(&c, &r), LoopDecision::Continue);
        match guard.record_step(&c, &r) {
            LoopDecision::Abort { kind, .. } => assert_eq!(kind, LoopKind::DirectRepeat),
            other => panic!("expected Abort, got {other:?}"),
        }
    }

    #[test]
    fn ping_pong_abab_nudges_then_aborts_on_second_cycle() {
        let mut guard = LoopGuard::default();
        let a = [tc("a", "edit_file", json!({"path": "x.rs", "step": 1}))];
        let b = [tc("b", "sh", json!({"cmd": "cargo test"}))];
        let ar = [tr("a", "edit_file", "ok", false)];
        let br = [tr("b", "sh", "failed", true)];

        assert_eq!(guard.record_step(&a, &ar), LoopDecision::Continue);
        assert_eq!(guard.record_step(&b, &br), LoopDecision::Continue);
        assert_eq!(guard.record_step(&a, &ar), LoopDecision::Continue);
        match guard.record_step(&b, &br) {
            LoopDecision::FallbackNudge { kind, .. } => assert_eq!(kind, LoopKind::PingPong),
            other => panic!("expected FallbackNudge, got {other:?}"),
        }

        assert_eq!(guard.record_step(&a, &ar), LoopDecision::Continue);
        assert_eq!(guard.record_step(&b, &br), LoopDecision::Continue);
        assert_eq!(guard.record_step(&a, &ar), LoopDecision::Continue);
        match guard.record_step(&b, &br) {
            LoopDecision::Abort { kind, .. } => assert_eq!(kind, LoopKind::PingPong),
            other => panic!("expected Abort, got {other:?}"),
        }
    }

    #[test]
    fn repeated_error_detects_across_different_commands_and_resets_on_success_or_new_error() {
        let mut guard = LoopGuard::default();
        let edit1 = [tc("e1", "edit_file", json!({"path": "a.rs", "v": 1}))];
        let edit2 = [tc("e2", "edit_file", json!({"path": "a.rs", "v": 2}))];
        let sh1 = [tc("s1", "sh", json!({"cmd": "cargo test --a"}))];
        let sh2 = [tc("s2", "sh", json!({"cmd": "cargo test --b"}))];
        let sh3 = [tc("s3", "sh", json!({"cmd": "cargo test --c"}))];

        assert_eq!(
            guard.record_step(&sh1, &[tr("s1", "sh", "error[E0599]: missing method", true)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&edit1, &[tr("e1", "edit_file", "ok", false)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(
                &sh2,
                &[tr("s2", "sh", "error[E0599]:\n  missing\tmethod", true)]
            ),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&edit2, &[tr("e2", "edit_file", "ok", false)]),
            LoopDecision::Continue
        );
        match guard.record_step(&sh3, &[tr("s3", "sh", "error[E0599]: missing method", true)]) {
            LoopDecision::FallbackNudge { kind, .. } => assert_eq!(kind, LoopKind::RepeatedError),
            other => panic!("expected RepeatedError nudge, got {other:?}"),
        }

        assert_eq!(
            guard.record_step(&sh1, &[tr("s1", "sh", "error A", true)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&sh2, &[tr("s2", "sh", "error B", true)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&sh3, &[tr("s3", "sh", "ok", false)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&sh1, &[tr("s1", "sh", "error A", true)]),
            LoopDecision::Continue
        );
        assert_eq!(
            guard.record_step(&sh2, &[tr("s2", "sh", "error A", true)]),
            LoopDecision::Continue
        );
    }

    #[test]
    fn json_key_order_is_canonicalized_and_reset_restores_nudge_budget() {
        let mut guard = LoopGuard::default();
        let c1 = [tc("1", "sh", json!({"a": 1, "b": {"y": 2, "x": 1}}))];
        let c2 = [tc("2", "sh", json!({"b": {"x": 1, "y": 2}, "a": 1}))];
        let c3 = [tc("3", "sh", json!({"a": 1, "b": {"x": 1, "y": 2}}))];
        let ok = [tr("x", "sh", "ok", false)];

        assert_eq!(guard.record_step(&c1, &ok), LoopDecision::Continue);
        assert_eq!(guard.record_step(&c2, &ok), LoopDecision::Continue);
        match guard.record_step(&c3, &ok) {
            LoopDecision::FallbackNudge { kind, .. } => assert_eq!(kind, LoopKind::DirectRepeat),
            other => panic!("expected FallbackNudge, got {other:?}"),
        }

        guard.reset();
        assert_eq!(guard.record_step(&c1, &ok), LoopDecision::Continue);
        assert_eq!(guard.record_step(&c2, &ok), LoopDecision::Continue);
        match guard.record_step(&c3, &ok) {
            LoopDecision::FallbackNudge { kind, .. } => assert_eq!(kind, LoopKind::DirectRepeat),
            other => panic!("expected FallbackNudge after reset, got {other:?}"),
        }
    }
}
