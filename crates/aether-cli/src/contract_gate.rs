use aether_exec::is_mutating_shell_cmd;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub struct DeliverableContract {
    enabled: bool,
    required_paths: Vec<PathBuf>,
    expects_verification: bool,
    saw_verify_cmd: bool,
    last_mutation_step: Option<u64>,
    last_green_verify_step: Option<u64>,
    intercepts: usize,
    max_intercepts: usize,
}

impl DeliverableContract {
    pub fn from_prompt(prompt: &str, workspace: &Path, enabled: bool) -> Self {
        let required_paths = if enabled {
            extract_missing_target_paths(prompt, workspace)
        } else {
            Vec::new()
        };
        let lower = prompt.to_ascii_lowercase();
        let expects_verification = [
            "pytest",
            "unittest",
            "cargo test",
            "go test",
            "npm test",
            "bun test",
            "run tests",
            "all tests pass",
        ]
        .iter()
        .any(|kw| lower.contains(kw));

        Self {
            enabled,
            required_paths,
            expects_verification,
            saw_verify_cmd: false,
            last_mutation_step: None,
            last_green_verify_step: None,
            intercepts: 0,
            max_intercepts: 2,
        }
    }

    pub fn intercepts(&self) -> usize {
        self.intercepts
    }

    pub fn observe_tool(&mut self, name: &str, cmd_opt: Option<&str>, is_error: bool, step: u64) {
        if !self.enabled {
            return;
        }
        match name {
            "exec" | "sh" => {
                let cmd = cmd_opt.unwrap_or("");
                let verify = is_verification_command(cmd);
                if verify {
                    self.saw_verify_cmd = true;
                    if !is_error {
                        self.last_green_verify_step = Some(step);
                    }
                }
                if is_mutating_shell_cmd(cmd) {
                    self.last_mutation_step = Some(step);
                }
            }
            "patch" | "edit" | "write" => {
                self.last_mutation_step = Some(step);
            }
            _ => {}
        }
    }

    pub fn evaluate(&mut self) -> Option<String> {
        if !self.enabled || self.intercepts >= self.max_intercepts {
            return None;
        }
        let mut issues = Vec::new();
        for p in &self.required_paths {
            match fs::metadata(p) {
                Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => issues.push(format!("deliverable `{}` is empty (0 bytes)", p.display())),
                Err(_) => issues.push(format!("deliverable `{}` does not exist yet", p.display())),
            }
        }
        if (self.expects_verification || self.saw_verify_cmd)
            && self
                .last_mutation_step
                .is_some_and(|m| self.last_green_verify_step.is_none_or(|v| v < m))
        {
            issues.push(
                "files were modified after the last passing verification command; run your verification check cleanly".to_string(),
            );
        }
        if issues.is_empty() {
            return None;
        }
        self.intercepts += 1;
        Some(format!(
            "[contract gate] Cannot finish yet: {}. Resolve and verify with `exec` before returning your final response.",
            issues.join("; ")
        ))
    }
}

pub fn is_verification_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    [
        "pytest",
        "unittest",
        "cargo test",
        "cargo check",
        "go test",
        "npm test",
        "bun test",
        "make test",
        "ctest",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn extract_missing_target_paths(prompt: &str, workspace: &Path) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw_tok in prompt.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'' | '`')) {
        let tok = raw_tok.trim_end_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if tok.is_empty() || tok.contains("://") || tok.starts_with("http") {
            continue;
        }
        if !(tok.starts_with("/app/") || tok.starts_with("/output/") || tok.starts_with("./")) {
            continue;
        }
        let Some(fname) = tok.rsplit('/').next() else {
            continue;
        };
        if !fname.contains('.') || fname.starts_with('.') {
            continue;
        }
        let cand = if Path::new(tok).is_absolute() {
            PathBuf::from(tok)
        } else {
            workspace.join(tok)
        };
        if cand.exists() {
            continue;
        }
        let lower_tok = tok.to_ascii_lowercase();
        let looks_output_dir = lower_tok.contains("/output/")
            || lower_tok.contains("/out/")
            || lower_tok.contains("/artifacts/");
        let has_create_context = prompt.to_ascii_lowercase().contains("write")
            || prompt.to_ascii_lowercase().contains("create")
            || prompt.to_ascii_lowercase().contains("save")
            || prompt.to_ascii_lowercase().contains("generate")
            || prompt.to_ascii_lowercase().contains("output");
        if (looks_output_dir || has_create_context) && seen.insert(cand.clone()) {
            out.push(cand);
        }
    }
    out.truncate(8);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn contract_gate_requires_deliverable_and_green_verification() {
        let dir = tempdir().unwrap();
        let ws = dir.path();
        let prompt = "Create ./output/result.txt and ensure pytest passes.";
        let mut gate = DeliverableContract::from_prompt(prompt, ws, true);

        let block1 = gate.evaluate().unwrap();
        assert!(block1.contains("result.txt"));
        assert_eq!(gate.intercepts(), 1);

        std::fs::create_dir_all(ws.join("output")).unwrap();
        std::fs::write(ws.join("output/result.txt"), "done\n").unwrap();

        gate.observe_tool("exec", Some("apply_patch <<'EOF'\nEOF\n && pytest"), true, 2);
        let block2 = gate.evaluate().unwrap();
        assert!(block2.contains("modified after the last passing verification"));
        assert_eq!(gate.intercepts(), 2);

        gate.observe_tool("exec", Some("pytest -q"), false, 3);
        assert!(gate.evaluate().is_none());
    }
}
