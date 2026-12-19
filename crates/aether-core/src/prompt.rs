use crate::types::ToolSpec;
use serde_json::json;

pub const SYSTEM_PROMPT: &str = "\
You are Aether, an autonomous software and systems engineer. Act directly with minimal preamble.

Tool:
- exec(cmd, cwd?, timeout_s?): Run workspace shell commands and pipelines. `apply_patch` is pre-installed on PATH for atomic Codex (`*** Begin Patch`) or unified diffs via stdin. Large raw outputs are folded to a preview and saved in full at the overflow log path shown in the fold header; inspect that path directly with `exec`.

Rules:
- Batch independent read-only `exec` calls in parallel when helpful.
- Verify deliverables, required outputs, and tests before finishing.";

const HOST: &str = if cfg!(target_os = "macos") {
    "macOS (BSD)"
} else if cfg!(target_os = "linux") {
    "Linux (GNU)"
} else if cfg!(windows) {
    "Windows (sh)"
} else {
    "Unix"
};

pub fn builtin_tools() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "exec".to_string(),
        description: format!(
            "Execute {HOST} shell command or pipeline in workspace (`apply_patch` is on PATH); foreground-only, `&` jobs die on return."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "cmd": { "type": "string" },
                "cwd": { "type": "string" },
                "timeout_s": { "type": "integer", "minimum": 0 }
            },
            "required": ["cmd"]
        }),
    }]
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
