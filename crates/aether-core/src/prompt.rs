use crate::types::ToolSpec;
use serde_json::json;

pub const SYSTEM_PROMPT: &str = "\
You are Aether, a direct software and systems agent. Skip preambles and ritual checklists.

Tools:
1. sh(cmd, timeout_s?): Run workspace shell commands. Outputs >3KB spill to disk with head/tail previews and a blob://<hash> handle.
2. patch(op, path, ...): Atomic file ops (read, hash_replace, replace, write). `read` returns `<line>:<2hex>|<text>` (or structural outline + blob handle on large files); use `hash_replace` with start_line/start_hash/end_line/end_hash to avoid whitespace drift.
3. ctx(op, ...): Manage DAG memory without breaking prompt prefix caching: checkpoint(label), rewind(target, note), mask(node_id), inspect_blob(blob, start_line?, max_lines?), status().

Rules:
- Batch independent read-only calls in one turn for parallel execution.
- Verify changes with real build/test commands before finishing.
- A live meter trails each turn: context size, cache hit %, cost, RSS, wall time.";

pub fn builtin_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "sh".to_string(),
            description: "Execute shell command in workspace. Large outputs spill to blob://<hash>."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "cmd": { "type": "string" },
                    "timeout_s": { "type": "integer", "minimum": 1, "maximum": 3600 }
                },
                "required": ["cmd"]
            }),
        },
        ToolSpec {
            name: "patch".to_string(),
            description: "Atomic file read/write/replace/hash_replace using line:hash anchors."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["read", "write", "replace", "hash_replace"] },
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 },
                    "start_hash": { "type": "string" },
                    "end_hash": { "type": "string" },
                    "content": { "type": "string" },
                    "old": { "type": "string" },
                    "new": { "type": "string" }
                },
                "required": ["op", "path"]
            }),
        },
        ToolSpec {
            name: "ctx".to_string(),
            description: "DAG session memory & blob inspector: checkpoint, rewind, mask, inspect_blob, status."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["checkpoint", "rewind", "mask", "inspect_blob", "status"] },
                    "label": { "type": "string" },
                    "target": { "type": "string" },
                    "note": { "type": "string" },
                    "node_id": { "type": "string" },
                    "blob": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "max_lines": { "type": "integer", "minimum": 1, "maximum": 400 }
                },
                "required": ["op"]
            }),
        },
    ]
}

pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let char_est = text.len().div_ceil(4);
    let word_est = text.split_whitespace().count().saturating_mul(13).div_ceil(10);
    char_est.max(word_est)
}

pub fn turn_zero_overhead_tokens() -> (usize, usize, usize) {
    let prompt_tokens = estimate_tokens(SYSTEM_PROMPT);
    let tools_json = serde_json::to_string(&builtin_tools()).unwrap_or_default();
    let tool_tokens = estimate_tokens(&tools_json);
    (prompt_tokens, tool_tokens, prompt_tokens + tool_tokens)
}
