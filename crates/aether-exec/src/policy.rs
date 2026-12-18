use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxPolicy {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("path escapes workspace boundary: {0}")]
    PathEscape(String),
    #[error("protected harness/git control path denied: {0}")]
    ProtectedPath(String),
    #[error("write operation denied under ReadOnly policy: {0}")]
    ReadOnlyViolation(String),
    #[error("blocked destructive shell command: {0}")]
    BlockedCommand(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct PolicyGate {
    workspace: PathBuf,
    policy: SandboxPolicy,
}

impl PolicyGate {
    pub fn new(workspace: impl AsRef<Path>, policy: SandboxPolicy) -> Self {
        let raw = workspace.as_ref();
        let canonical = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());
        Self {
            workspace: canonical,
            policy,
        }
    }

    pub fn policy(&self) -> SandboxPolicy {
        self.policy
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn resolve_path(&self, rel_or_abs: &str, is_write: bool) -> Result<PathBuf, PolicyError> {
        if is_write && self.policy == SandboxPolicy::ReadOnly {
            return Err(PolicyError::ReadOnlyViolation(rel_or_abs.to_string()));
        }

        let candidate = Path::new(rel_or_abs);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace.join(candidate)
        };

        if self.policy == SandboxPolicy::FullAccess {
            return Ok(joined);
        }

        let normalized = normalize_lexically(&joined);
        let resolved = if let Ok(canon_existing) = joined.canonicalize() {
            if !canon_existing.starts_with(&self.workspace) {
                return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
            }
            canon_existing
        } else {
            let mut ancestor = normalized.parent();
            let mut found = None;
            while let Some(p) = ancestor {
                if p.exists() {
                    let canon_parent = p.canonicalize()?;
                    if !canon_parent.starts_with(&self.workspace) {
                        return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
                    }
                    let tail = normalized.strip_prefix(p).unwrap_or_else(|_| Path::new(""));
                    found = Some(canon_parent.join(tail));
                    break;
                }
                ancestor = p.parent();
            }
            match found {
                Some(p) => p,
                None => {
                    if !normalized.starts_with(&self.workspace) {
                        return Err(PolicyError::PathEscape(rel_or_abs.to_string()));
                    }
                    normalized
                }
            }
        };

        if is_write {
            if let Ok(rel) = resolved.strip_prefix(&self.workspace) {
                if is_protected_rel_path(rel) {
                    return Err(PolicyError::ProtectedPath(rel_or_abs.to_string()));
                }
            }
        }

        Ok(resolved)
    }

    pub fn check_shell(&self, cmd: &str) -> Result<(), PolicyError> {
        self.check_shell_with_seatbelt(cmd, false)
    }

    pub fn check_shell_with_seatbelt(
        &self,
        cmd: &str,
        seatbelt_active: bool,
    ) -> Result<(), PolicyError> {
        let lower = cmd.to_ascii_lowercase();
        let compact: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
        let blocked_patterns = [
            "rm -rf /",
            "rm -rf /*",
            "rm -fr /",
            "rm -r -f /",
            ":(){:|:&};:",
            ":(){ :|:& };:",
            "mkfs.",
            "dd if=/dev/zero of=/dev/",
            ">/dev/sda",
            "> /dev/sda",
            "shutdown -h",
        ];
        for pat in blocked_patterns {
            if compact.contains(pat) {
                return Err(PolicyError::BlockedCommand(pat.to_string()));
            }
        }
        if self.policy == SandboxPolicy::ReadOnly && !seatbelt_active {
            if let Some(tok) = first_shell_mutation_token(cmd) {
                return Err(PolicyError::ReadOnlyViolation(format!(
                    "blocked token `{tok}` in: {cmd}"
                )));
            }
        }
        Ok(())
    }
}

const BARE_MUTATING_COMMANDS: &[&str] = &[
    "rm",
    "rmdir",
    "unlink",
    "mv",
    "cp",
    "mkdir",
    "touch",
    "tee",
    "ln",
    "chmod",
    "chown",
    "patch",
    "apply_patch",
    "install",
    "dd",
    "truncate",
    "perl",
    "ruby",
    "node",
    "make",
    "sh",
    "bash",
    "zsh",
];

const COMMAND_WRAPPERS: &[&str] = &[
    "env", "xargs", "time", "nohup", "nice", "command", "builtin", "exec", "stdbuf", "timeout",
    "sudo", "doas", "if", "then", "else", "elif", "do", "while", "until", "!", "{", "}",
];

const GIT_MUTATING_SUBCOMMANDS: &[&str] = &[
    "commit",
    "push",
    "checkout",
    "reset",
    "apply",
    "stash",
    "clean",
    "restore",
    "add",
    "rm",
    "mv",
    "merge",
    "rebase",
    "pull",
    "cherry-pick",
    "revert",
    "switch",
    "am",
];

const GIT_OPTIONS_WITH_VALUE: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--config-env",
];

const CARGO_MUTATING_SUBCOMMANDS: &[&str] = &[
    "build", "test", "fmt", "fix", "run", "clean", "install", "add", "remove", "update",
];

const FIND_MUTATING_FLAGS: &[&str] = &["-delete", "-fprint", "-fprint0", "-fprintf", "-fls"];

const FIND_EXEC_FLAGS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

const SAFE_REDIRECT_SINKS: &[&str] = &["/dev/null", "/dev/stdout", "/dev/stderr"];

pub fn is_mutating_shell_cmd(cmd: &str) -> bool {
    first_shell_mutation_token(cmd).is_some()
}

pub fn first_shell_mutation_token(cmd: &str) -> Option<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut segment: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                in_word = true;
                match chars.get(i + 1) {
                    Some('\n') => {}
                    Some(&next) => word.push(next),
                    None => {}
                }
                i += 2;
            }
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\' if i + 1 < chars.len() => {
                            let next = chars[i + 1];
                            if !matches!(next, '"' | '\\' | '$' | '`') {
                                word.push('\\');
                            }
                            word.push(next);
                            i += 2;
                        }
                        '$' if chars.get(i + 1) == Some(&'(') => {
                            let (inner, next) = extract_paren_body(&chars, i + 2);
                            if let Some(tok) = first_shell_mutation_token(&inner) {
                                return Some(tok);
                            }
                            i = next;
                        }
                        '`' => {
                            let mut end = i + 1;
                            while end < chars.len() && chars[end] != '`' {
                                if chars[end] == '\\' {
                                    end += 1;
                                }
                                end += 1;
                            }
                            let stop = end.min(chars.len());
                            let inner: String = chars[(i + 1).min(stop)..stop].iter().collect();
                            if let Some(tok) = first_shell_mutation_token(&inner) {
                                return Some(tok);
                            }
                            i = end + 1;
                        }
                        other => {
                            word.push(other);
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
            '#' if !in_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '&' if chars.get(i + 1) == Some(&'>') => {
                i += 1;
            }
            ';' | '|' | '&' | '(' | ')' | '\n' | '`' => {
                flush_word(&mut word, &mut in_word, &mut segment);
                if let Some(tok) = words_mutation_token(&segment) {
                    return Some(tok);
                }
                segment.clear();
                i += 1;
            }
            '<' => {
                flush_word(&mut word, &mut in_word, &mut segment);
                i += 1;
                if chars.get(i) == Some(&'&') {
                    i += 1;
                }
            }
            '>' => {
                flush_word(&mut word, &mut in_word, &mut segment);
                match classify_redirect(&chars, i) {
                    RedirectKind::Benign(next) => i = next,
                    RedirectKind::Mutating => return Some(">".to_string()),
                }
            }
            c if c.is_whitespace() => {
                flush_word(&mut word, &mut in_word, &mut segment);
                i += 1;
            }
            other => {
                in_word = true;
                word.push(other);
                i += 1;
            }
        }
    }
    flush_word(&mut word, &mut in_word, &mut segment);
    words_mutation_token(&segment)
}

enum RedirectKind {
    Benign(usize),
    Mutating,
}

fn classify_redirect(chars: &[char], at: usize) -> RedirectKind {
    if at > 0 && chars[at - 1] == '=' {
        return RedirectKind::Benign(at + 1);
    }
    let mut j = at + 1;
    if chars.get(j) == Some(&'>') {
        j += 1;
    }
    if chars.get(j) == Some(&'=') {
        return RedirectKind::Benign(j + 1);
    }
    if chars.get(j) == Some(&'&') {
        return match chars.get(j + 1) {
            Some(d) if d.is_ascii_digit() || *d == '-' => RedirectKind::Benign(j + 2),
            _ => RedirectKind::Mutating,
        };
    }
    if chars.get(j) == Some(&'|') {
        j += 1;
    }
    while chars.get(j).is_some_and(|c| *c == ' ' || *c == '\t') {
        j += 1;
    }
    let quote = match chars.get(j) {
        Some(&q) if q == '\'' || q == '"' => {
            j += 1;
            Some(q)
        }
        _ => None,
    };
    let mut target = String::new();
    let mut k = j;
    while let Some(&ch) = chars.get(k) {
        if ch.is_whitespace() || matches!(ch, '\'' | '"' | ';' | '|' | '&' | '(' | ')' | '<' | '>')
        {
            break;
        }
        target.push(ch);
        k += 1;
    }
    if !SAFE_REDIRECT_SINKS.contains(&target.as_str()) {
        return RedirectKind::Mutating;
    }
    if quote.is_some() && chars.get(k) == quote.as_ref() {
        k += 1;
    }
    RedirectKind::Benign(k)
}

fn extract_paren_body(chars: &[char], start: usize) -> (String, usize) {
    let mut depth = 1usize;
    let mut i = start;
    let mut in_single = false;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                in_single = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '\\' => i += 1,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        let inner: String = chars[start..i].iter().collect();
                        return (inner, i + 1);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let inner: String = chars[start.min(chars.len())..].iter().collect();
    (inner, chars.len())
}

fn flush_word(word: &mut String, in_word: &mut bool, segment: &mut Vec<String>) {
    if *in_word {
        segment.push(std::mem::take(word));
        *in_word = false;
    }
}

fn is_assignment_word(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    let name = &word[..eq];
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn command_basename(word: &str) -> String {
    word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase()
}

fn is_python_name(name: &str) -> bool {
    name.strip_prefix("python")
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn words_mutation_token(words: &[String]) -> Option<String> {
    let mut i = 0;
    let mut after_wrapper = false;
    while i < words.len() {
        let word = words[i].as_str();
        if after_wrapper
            && (word.starts_with('-') || word.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            i += 1;
            continue;
        }
        if is_assignment_word(word) {
            i += 1;
            continue;
        }
        let name = command_basename(word);
        if COMMAND_WRAPPERS.contains(&name.as_str()) {
            after_wrapper = true;
            i += 1;
            continue;
        }
        let args = &words[i + 1..];
        if let Some(tok) = command_mutation_token(&name, args) {
            return Some(tok);
        }
        for (k, arg) in args.iter().enumerate() {
            if FIND_EXEC_FLAGS.contains(&arg.as_str()) {
                if let Some(tok) = words_mutation_token(&args[k + 1..]) {
                    return Some(tok);
                }
            }
        }
        return None;
    }
    None
}

fn command_mutation_token(name: &str, args: &[String]) -> Option<String> {
    if BARE_MUTATING_COMMANDS.contains(&name) || is_python_name(name) {
        return Some(name.to_string());
    }
    match name {
        "git" => {
            let sub = git_subcommand(args)?;
            GIT_MUTATING_SUBCOMMANDS
                .contains(&sub)
                .then(|| format!("git {sub}"))
        }
        "cargo" => {
            let sub = args
                .iter()
                .map(String::as_str)
                .find(|a| !a.starts_with('+') && !a.starts_with('-'))?;
            CARGO_MUTATING_SUBCOMMANDS
                .contains(&sub)
                .then(|| format!("cargo {sub}"))
        }
        "sed" => args
            .iter()
            .any(|a| is_sed_in_place_flag(a))
            .then(|| "sed -i".to_string()),
        "find" => args
            .iter()
            .find(|a| FIND_MUTATING_FLAGS.contains(&a.as_str()))
            .map(|a| format!("find {a}")),
        "curl" => curl_output_token(args),
        _ => None,
    }
}

fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if GIT_OPTIONS_WITH_VALUE.contains(&arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(arg);
    }
    None
}

fn is_sed_in_place_flag(arg: &str) -> bool {
    if arg == "--in-place" || arg.starts_with("--in-place=") {
        return true;
    }
    let Some(cluster) = arg.strip_prefix('-') else {
        return false;
    };
    if cluster.starts_with('-') || cluster.is_empty() {
        return false;
    }
    cluster.starts_with('i')
        || (cluster.chars().all(|c| c.is_ascii_alphabetic()) && cluster.contains('i'))
}

fn curl_output_token(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-O" | "--remote-name") {
            return Some(format!("curl {arg}"));
        }
        let target = if arg == "-o" || arg == "--output" {
            i += 1;
            Some((arg, args.get(i).map(String::as_str).unwrap_or("")))
        } else if let Some(dest) = arg.strip_prefix("--output=") {
            Some(("--output", dest))
        } else if let Some(dest) = arg.strip_prefix("-o") {
            Some(("-o", dest))
        } else {
            None
        };
        if let Some((flag, dest)) = target {
            if dest != "-" && !SAFE_REDIRECT_SINKS.contains(&dest) {
                return Some(format!("curl {flag}"));
            }
        }
        i += 1;
    }
    None
}

fn is_protected_rel_path(rel: &Path) -> bool {
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if comps.first().map(String::as_str) == Some(".aether") {
        return true;
    }
    if comps.first().map(String::as_str) == Some(".git") {
        if let Some(second) = comps.get(1).map(String::as_str) {
            return second == "hooks" || second == "config";
        }
    }
    false
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut stack = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn read_only_allows_reads_with_benign_redirects_and_quoted_operators() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        for cmd in [
            "awk 'NR>=196 {print}' src/main.rs",
            "echo probe 2>&1",
            "grep -c \"=>\" src/lib.rs",
            "rg foo 2>/dev/null",
            "cat file > /dev/null",
            "cat file 1>&2",
            "cargo --version >&2",
            "ls | head -n 5 2>&1",
            "grep rm notes.txt",
            "git log --oneline -n 5",
            "git status && git diff HEAD~1",
            "echo 'a > b'",
            "find . -name '*.rs' -print",
            "sed -n '1,5p' file",
            "curl -s -o /dev/null -w '%{http_code}' http://localhost:1",
            "cat # a > b",
        ] {
            assert!(ro.check_shell(cmd).is_ok(), "{cmd}");
            assert!(!is_mutating_shell_cmd(cmd), "{cmd}");
            assert_eq!(first_shell_mutation_token(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn read_only_denies_mutations_and_names_the_matched_token() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        for (cmd, tok) in [
            ("echo x > out.txt", ">"),
            ("echo x >> out.txt", ">"),
            ("cat x &> out.log", ">"),
            ("/bin/rm foo", "rm"),
            ("git clean -fd", "git clean"),
            ("git -C sub commit -m x", "git commit"),
            ("find . -delete", "find -delete"),
            ("curl -o f url", "curl -o"),
            ("curl --output=f url", "curl --output"),
            ("sed -i s/a/b/ file", "sed -i"),
            ("ls | xargs rm", "rm"),
            ("cargo build", "cargo build"),
            ("FOO=1 python3 x.py", "python3"),
            ("echo $(touch a)", "touch"),
            ("echo \"$(touch a)\"", "touch"),
            ("find . -exec mv {} /tmp \\;", "mv"),
            ("cd sub && tee log", "tee"),
        ] {
            let err = ro.check_shell(cmd).unwrap_err();
            assert!(
                matches!(err, PolicyError::ReadOnlyViolation(_)),
                "{cmd}: {err}"
            );
            let msg = err.to_string();
            assert!(msg.contains(&format!("`{tok}`")), "{cmd}: {msg}");
            assert!(msg.contains(cmd), "{cmd}: {msg}");
            assert!(is_mutating_shell_cmd(cmd), "{cmd}");
        }
    }

    #[test]
    fn seatbelt_active_skips_read_only_heuristic_but_keeps_blocked_patterns() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(ro
            .check_shell_with_seatbelt("echo x > out.txt", true)
            .is_ok());
        assert!(ro.check_shell_with_seatbelt("/bin/rm foo", true).is_ok());
        assert!(ro
            .check_shell_with_seatbelt("echo x > out.txt", false)
            .is_err());
        assert!(ro.check_shell("echo x > out.txt").is_err());

        let blocked = ["rm", "-rf", "/"].join(" ");
        assert!(matches!(
            ro.check_shell_with_seatbelt(&blocked, true),
            Err(PolicyError::BlockedCommand(_))
        ));
        assert!(matches!(
            ro.check_shell_with_seatbelt(&blocked, false),
            Err(PolicyError::BlockedCommand(_))
        ));
    }

    #[test]
    fn write_policies_do_not_apply_the_read_only_heuristic() {
        let dir = tempdir().unwrap();
        for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
            let gate = PolicyGate::new(dir.path(), policy);
            assert!(gate.check_shell("echo x > out.txt").is_ok());
            assert!(gate.check_shell("git commit -m x").is_ok());
        }
    }
}
