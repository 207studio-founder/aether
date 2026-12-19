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

    const SYSTEM_PROMPT_BLAKE3: &str =
        "e4378eec93f42cee5361814d7b31d84e68a8f8f19cd962611bad44d79f469741";
    const TOOLS_BLAKE3: &str =
        "a76c05cca25c46158151ac7312c16d29fa8488c69ec7fa40002a68efe1a3dafb";

    fn tools_json_host_neutral() -> String {
        serde_json::to_string(&builtin_tools())
            .unwrap()
            .replace("macOS (BSD)", "<host>")
            .replace("Linux (GNU)", "<host>")
            .replace("Windows (sh)", "<host>")
            .replace("Unix shell", "<host> shell")
    }

    #[test]
    fn system_prompt_and_builtin_tools_bytes_stay_locked() {
        assert_eq!(
            blake3::hash(SYSTEM_PROMPT.as_bytes()).to_hex().as_str(),
            SYSTEM_PROMPT_BLAKE3
        );
        assert_eq!(estimate_tokens(SYSTEM_PROMPT), 145);
        assert_eq!(
            blake3::hash(tools_json_host_neutral().as_bytes())
                .to_hex()
                .as_str(),
            TOOLS_BLAKE3
        );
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
