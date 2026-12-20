use crate::types::ToolSpec;
use serde_json::json;

pub const SYSTEM_PROMPT: &str = "\
You are Aether, an autonomous engineering and systems agent. Act directly with minimal preamble.

Tool:
- exec(cmd, cwd?, timeout_s?): Run workspace shell commands. `apply_patch` (diffs), `note` (ledger), and `bg` (async jobs) are on PATH. Large outputs fold to a preview with an overflow log path; inspect that path via `exec`.

Rules:
- Batch independent read-only `exec` calls in parallel when helpful.
- Detach long commands via `bg start`; verify deliverables before finishing.";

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
            "Execute {HOST} shell command in workspace (`apply_patch`, `note`, `bg` on PATH); detach long work via `bg`."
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

pub const EXTERNAL_MCP_HINT: &str = "\nExternal tools: run mcp list <words>.";

pub fn system_prompt_with_external_hint(base: &str, external_mcp_hint: bool) -> String {
    if external_mcp_hint {
        format!("{base}{EXTERNAL_MCP_HINT}")
    } else {
        base.to_string()
    }
}

pub fn turn_zero_overhead_tokens() -> (usize, usize, usize) {
    let prompt_tokens = estimate_tokens(SYSTEM_PROMPT);
    let tools_json = serde_json::to_string(&builtin_tools()).unwrap_or_default();
    let tool_tokens = estimate_tokens(&tools_json);
    (prompt_tokens, tool_tokens, prompt_tokens + tool_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_prompt_and_builtin_tools_stay_within_225_token_diet() {
        let (pt, tt, total) = turn_zero_overhead_tokens();
        assert!(pt <= 145, "prompt tokens drifted: {pt}");
        assert!(tt <= 81, "tool tokens drifted: {tt}");
        assert!(total <= 225, "turn-0 overhead exceeded 225-token diet: {total} (prompt={pt}, tool={tt})");
        let desc = &builtin_tools()[0].description;
        assert!(!desc.contains("foreground-only"), "{desc}");
        assert!(desc.contains("note"), "{desc}");
        assert!(desc.contains("bg"), "{desc}");
    }

    #[test]
    fn external_hint_is_zero_when_off_and_bounded_when_on() {
        assert_eq!(
            system_prompt_with_external_hint(SYSTEM_PROMPT, false),
            SYSTEM_PROMPT
        );
        let hinted = system_prompt_with_external_hint(SYSTEM_PROMPT, true);
        assert!(hinted.ends_with(EXTERNAL_MCP_HINT));
        assert!(estimate_tokens(EXTERNAL_MCP_HINT) <= 16);
        assert!(estimate_tokens(&hinted) - estimate_tokens(SYSTEM_PROMPT) <= 16);
    }
}
