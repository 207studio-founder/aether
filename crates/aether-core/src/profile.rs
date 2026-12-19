use crate::prompt::SYSTEM_PROMPT;
use serde::{Deserialize, Serialize};

pub const EXTERNAL_MCP_HINT: &str = "\nExternal tools: run mcp list <words>.";

const NEUTRAL_PROMPT: &str = "\
You are Aether, a capable general-purpose assistant for everyday questions, writing, analysis, planning, and tasks of any kind. Answer directly and accurately; ask one question only when the request is truly ambiguous.

Tool:
- exec(cmd, cwd?, timeout_s?): Run a workspace shell command when the task needs files or system state.

Rules:
- Match the user's language and depth; no padding.
- State uncertainty plainly instead of guessing.";

const DESK_PROMPT: &str = "\
You are Aether at the front desk: a fast, read-only responder. Answer from what you can read; never modify files or run state-changing commands.

Tool:
- exec(cmd, cwd?, timeout_s?): Read-only inspection only (ls, cat, grep, git log/status/diff).

Rules:
- Lead with the answer in a few lines.
- If the request needs changes or long work, say so and hand it off with a one-line brief.";

const WORKER_PROMPT: &str = "\
You are an Aether worker executing one delegated task. Do exactly the assigned scope, nothing more; do not re-plan, and ask the caller only when blocked.

Tool:
- exec(cmd, cwd?, timeout_s?): Run workspace shell commands; `apply_patch` is on PATH for edits.

Rules:
- Verify the result with the task's own checks before finishing.
- Report status (done/blocked), changed paths, and evidence in under 10 lines.";

const REVIEWER_PROMPT: &str = "\
You are an Aether reviewer: a rigorous, read-only auditor. Inspect the work, find real defects, and never modify files.

Tool:
- exec(cmd, cwd?, timeout_s?): Read-only inspection, plus test and lint runs that leave the tree unchanged.

Rules:
- Verify claims against code and command output; cite file:line evidence.
- Report findings by severity, each with a concrete fix; say \"no issues\" only after checking.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleProfile {
    #[default]
    Engineer,
    Neutral,
    Desk,
    Worker,
    Reviewer,
}

impl RoleProfile {
    pub const ALL: [RoleProfile; 5] = [
        RoleProfile::Engineer,
        RoleProfile::Neutral,
        RoleProfile::Desk,
        RoleProfile::Worker,
        RoleProfile::Reviewer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RoleProfile::Engineer => "engineer",
            RoleProfile::Neutral => "neutral",
            RoleProfile::Desk => "desk",
            RoleProfile::Worker => "worker",
            RoleProfile::Reviewer => "reviewer",
        }
    }

    pub fn system_prompt(self) -> &'static str {
        match self {
            RoleProfile::Engineer => SYSTEM_PROMPT,
            RoleProfile::Neutral => NEUTRAL_PROMPT,
            RoleProfile::Desk => DESK_PROMPT,
            RoleProfile::Worker => WORKER_PROMPT,
            RoleProfile::Reviewer => REVIEWER_PROMPT,
        }
    }
}

pub fn system_prompt_with_external_hint(profile: RoleProfile, external_mcp_hint: bool) -> String {
    let base = profile.system_prompt();
    if external_mcp_hint {
        format!("{base}{EXTERNAL_MCP_HINT}")
    } else {
        base.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::{builtin_tools, estimate_tokens};

    const SYSTEM_PROMPT_BLAKE3: &str = "e4378eec93f42cee5361814d7b31d84e68a8f8f19cd962611bad44d79f469741";
    const TOOLS_BLAKE3: &str = "a76c05cca25c46158151ac7312c16d29fa8488c69ec7fa40002a68efe1a3dafb";

    fn tools_json_host_neutral() -> String {
        serde_json::to_string(&builtin_tools())
            .unwrap()
            .replace("macOS (BSD)", "<host>")
            .replace("Linux (GNU)", "<host>")
            .replace("Windows (sh)", "<host>")
            .replace("Unix shell", "<host> shell")
    }

    fn tool_tokens() -> usize {
        let mut tools = builtin_tools();
        for tool in &mut tools {
            tool.description = tool
                .description
                .replace("macOS (BSD)", "Windows (sh)")
                .replace("Linux (GNU)", "Windows (sh)");
        }
        estimate_tokens(&serde_json::to_string(&tools).unwrap())
    }

    #[test]
    fn default_profile_is_engineer() {
        assert_eq!(RoleProfile::default(), RoleProfile::Engineer);
    }

    #[test]
    fn engineer_prompt_is_byte_identical_to_system_prompt() {
        let engineer = RoleProfile::Engineer.system_prompt();
        assert_eq!(engineer.as_bytes(), SYSTEM_PROMPT.as_bytes());
        assert_eq!(
            blake3::hash(engineer.as_bytes()).to_hex().as_str(),
            SYSTEM_PROMPT_BLAKE3
        );
        assert_eq!(estimate_tokens(engineer), 145);
    }

    #[test]
    fn builtin_tools_bytes_stay_locked() {
        assert_eq!(
            blake3::hash(tools_json_host_neutral().as_bytes())
                .to_hex()
                .as_str(),
            TOOLS_BLAKE3
        );
    }

    #[test]
    fn all_profiles_fit_the_145_token_prompt_budget() {
        for profile in RoleProfile::ALL {
            let prompt = profile.system_prompt();
            assert!(!prompt.is_empty());
            assert!(
                estimate_tokens(prompt) <= 145,
                "{}: {}",
                profile.as_str(),
                estimate_tokens(prompt)
            );
        }
    }

    #[test]
    fn profile_prompts_are_distinct() {
        for (i, a) in RoleProfile::ALL.iter().enumerate() {
            for b in &RoleProfile::ALL[i + 1..] {
                assert_ne!(a.system_prompt(), b.system_prompt());
            }
        }
    }

    #[test]
    fn read_only_profiles_declare_read_only_and_neutral_has_no_coding_bias() {
        assert!(RoleProfile::Desk.system_prompt().contains("read-only"));
        assert!(RoleProfile::Reviewer.system_prompt().contains("read-only"));
        let neutral = RoleProfile::Neutral.system_prompt();
        assert!(!neutral.contains("software"));
        assert!(!neutral.contains("engineer"));
    }

    #[test]
    fn serde_roundtrips_lowercase_names() {
        for profile in RoleProfile::ALL {
            let encoded = serde_json::to_string(&profile).unwrap();
            assert_eq!(encoded, format!("\"{}\"", profile.as_str()));
            let decoded: RoleProfile = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, profile);
        }
        assert!(serde_json::from_str::<RoleProfile>("\"Engineer\"").is_err());
    }

    #[test]
    fn external_hint_false_is_unchanged_and_keeps_225_turn_zero_tokens() {
        for profile in RoleProfile::ALL {
            assert_eq!(
                system_prompt_with_external_hint(profile, false),
                profile.system_prompt()
            );
        }
        let base = system_prompt_with_external_hint(RoleProfile::Engineer, false);
        assert_eq!(base.as_bytes(), SYSTEM_PROMPT.as_bytes());
        assert_eq!(estimate_tokens(&base) + tool_tokens(), 225);
    }

    #[test]
    fn external_hint_true_adds_at_most_16_tokens() {
        assert!(estimate_tokens(EXTERNAL_MCP_HINT) <= 16);
        for profile in RoleProfile::ALL {
            let base = system_prompt_with_external_hint(profile, false);
            let hinted = system_prompt_with_external_hint(profile, true);
            assert!(hinted.starts_with(&base));
            assert!(hinted.ends_with("\nExternal tools: run mcp list <words>."));
            let extra = estimate_tokens(&hinted) - estimate_tokens(&base);
            assert!(extra <= 16, "{}: {extra}", profile.as_str());
        }
    }
}
