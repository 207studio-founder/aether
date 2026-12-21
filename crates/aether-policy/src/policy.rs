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
    #[error("workspace escape denied: {0} resolves outside the workspace")]
    PathEscape(String),
    #[error("protected harness/git control path denied: {0}")]
    ProtectedPath(String),
    #[error("read-only mutation denied: {0}")]
    ReadOnlyViolation(String),
    #[error("blocked destructive shell command: {0}")]
    BlockedCommand(String),
    #[error("external read root not authorized: {0}")]
    ReadRootNotAuthorized(String),
    #[error("write scratch not authorized: {0}")]
    WriteScratchNotAuthorized(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct PolicyGate {
    workspace: PathBuf,
    policy: SandboxPolicy,
    read_roots: Vec<PathBuf>,
    write_scratch: Option<PathBuf>,
}

impl PolicyGate {
    pub fn new(workspace: impl AsRef<Path>, policy: SandboxPolicy) -> Self {
        let raw = workspace.as_ref();
        let canonical = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());
        Self {
            workspace: canonical,
            policy,
            read_roots: Vec::new(),
            write_scratch: None,
        }
    }

    pub fn with_operator_roots(mut self, read_roots: Vec<PathBuf>, write_scratch: Option<PathBuf>) -> Self {
        self.read_roots = read_roots;
        self.write_scratch = write_scratch;
        self
    }

    pub fn read_roots(&self) -> &[PathBuf] {
        &self.read_roots
    }

    pub fn write_scratch(&self) -> Option<&Path> {
        self.write_scratch.as_deref()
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

        let Some(resolved) = contain_under(&joined, &self.workspace)? else {
            return self.resolve_external(&joined, rel_or_abs, is_write);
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

    fn resolve_external(&self, joined: &Path, raw: &str, is_write: bool) -> Result<PathBuf, PolicyError> {
        for root in &self.read_roots {
            if let Some(inside) = contain_under(joined, root)? {
                if is_write {
                    return Err(PolicyError::ReadOnlyViolation(format!(
                        "{raw} is inside read-only external root {}",
                        root.display()
                    )));
                }
                return Ok(inside);
            }
        }
        if !is_write {
            if let Some(scratch) = self.write_scratch.as_deref() {
                if let Some(inside) = contain_under(joined, scratch)? {
                    return Ok(inside);
                }
            }
            return Err(PolicyError::ReadRootNotAuthorized(format!(
                "{raw} is outside the workspace and every --read-root"
            )));
        }
        Err(PolicyError::PathEscape(raw.to_string()))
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
            concat!("rm -rf /", "*"),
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

fn contain_under(joined: &Path, base: &Path) -> Result<Option<PathBuf>, PolicyError> {
    if let Ok(canon_existing) = joined.canonicalize() {
        return Ok(canon_existing.starts_with(base).then_some(canon_existing));
    }
    let normalized = normalize_lexically(joined);
    let mut ancestor = normalized.parent();
    while let Some(p) = ancestor {
        if p.exists() {
            let canon_parent = p.canonicalize()?;
            if !canon_parent.starts_with(base) {
                return Ok(None);
            }
            let tail = normalized.strip_prefix(p).unwrap_or_else(|_| Path::new(""));
            return Ok(Some(canon_parent.join(tail)));
        }
        ancestor = p.parent();
    }
    Ok(normalized.starts_with(base).then_some(normalized))
}

const PROTECTED_CREDENTIAL_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".config/gcloud",
    ".config/gh",
    ".config/aether",
    ".local/share/aether",
    "Library/Keychains",
    "Library/Application Support/aether",
    ".claude.json",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".gemini/oauth_creds.json",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorRootKind {
    ReadRoot,
    WriteScratch,
}

pub struct OperatorRootGuards<'a> {
    pub workspace: &'a Path,
    pub vault_dir: Option<&'a Path>,
    pub home: Option<&'a Path>,
    pub disjoint_from: &'a [PathBuf],
}

pub fn authorize_operator_root(
    raw: &Path,
    kind: OperatorRootKind,
    guards: &OperatorRootGuards<'_>,
) -> Result<PathBuf, PolicyError> {
    let deny = |reason: String| match kind {
        OperatorRootKind::ReadRoot => PolicyError::ReadRootNotAuthorized(reason),
        OperatorRootKind::WriteScratch => PolicyError::WriteScratchNotAuthorized(reason),
    };
    let shown = raw.display().to_string();
    let canon = raw
        .canonicalize()
        .map_err(|e| deny(format!("{shown}: cannot resolve ({e})")))?;
    if !canon.is_dir() {
        return Err(deny(format!("{shown}: not a directory")));
    }
    if cfg!(target_os = "macos") && crate::sandbox::sanitize_sbpl_path(&canon).is_err() {
        return Err(deny(format!("{shown}: path contains characters unsafe for Seatbelt rules")));
    }
    let overlaps = |other: &Path| canon.starts_with(other) || other.starts_with(&canon);
    let with_canon = |p: &Path| {
        let c = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        [p.to_path_buf(), c]
    };
    if with_canon(guards.workspace).iter().any(|p| overlaps(p)) {
        return Err(deny(format!("{shown}: overlaps the workspace")));
    }
    if let Some(vault) = guards.vault_dir {
        if with_canon(vault).iter().any(|p| overlaps(p)) {
            return Err(deny(format!("{shown}: overlaps the Aether credential vault")));
        }
    }
    if let Some(home) = guards.home {
        for rel in PROTECTED_CREDENTIAL_PATHS {
            let protected = home.join(rel);
            if with_canon(&protected).iter().any(|p| overlaps(p)) {
                return Err(deny(format!(
                    "{shown}: overlaps protected credential path {}",
                    protected.display()
                )));
            }
        }
    }
    if let Some(other) = guards.disjoint_from.iter().find(|p| overlaps(p)) {
        return Err(deny(format!(
            "{shown}: overlaps another operator root {}",
            other.display()
        )));
    }
    Ok(canon)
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

const WINDOWS_MUTATING_COMMANDS: &[&str] = &[
    "cmd",
    "powershell",
    "pwsh",
    "del",
    "erase",
    "rd",
    "rmdir",
    "ren",
    "rename",
    "move",
    "xcopy",
    "robocopy",
    "attrib",
    "icacls",
    "takeown",
    "reg",
    "sc",
    "net",
    "schtasks",
    "wmic",
    "taskkill",
];

const WINDOWS_EXECUTABLE_SUFFIXES: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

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
    first_shell_mutation_token_for(cmd, cfg!(windows))
}

fn first_shell_mutation_token_for(cmd: &str, windows: bool) -> Option<String> {
    let native = scan_mutation_token(cmd, windows, windows);
    if windows && native.is_none() {
        return scan_mutation_token(cmd, true, false);
    }
    native
}

fn scan_mutation_token(cmd: &str, windows: bool, keep_backslash: bool) -> Option<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut segment: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if keep_backslash && keeps_windows_backslash(chars.get(i + 1).copied()) => {
                in_word = true;
                word.push('\\');
                i += 1;
            }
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
                            if let Some(tok) = scan_mutation_token(&inner, windows, keep_backslash) {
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
                            if let Some(tok) = scan_mutation_token(&inner, windows, keep_backslash) {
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
                if let Some(tok) = words_mutation_token(&segment, windows) {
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
    words_mutation_token(&segment, windows)
}

enum RedirectKind {
    Benign(usize),
    Mutating,
}

fn classify_redirect(chars: &[char], at: usize) -> RedirectKind {
    let mut j = at + 1;
    if chars.get(j) == Some(&'>') {
        j += 1;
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

fn command_basename(word: &str, windows: bool) -> String {
    if !windows {
        return word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase();
    }
    let base = word
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .to_ascii_lowercase();
    for suffix in WINDOWS_EXECUTABLE_SUFFIXES {
        if let Some(stem) = base.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    base
}

fn keeps_windows_backslash(next: Option<char>) -> bool {
    next.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_python_name(name: &str) -> bool {
    name.strip_prefix("python")
        .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

fn words_mutation_token(words: &[String], windows: bool) -> Option<String> {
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
        let name = command_basename(word, windows);
        if COMMAND_WRAPPERS.contains(&name.as_str()) {
            after_wrapper = true;
            i += 1;
            continue;
        }
        let args = &words[i + 1..];
        if let Some(tok) = command_mutation_token(&name, args, windows) {
            return Some(tok);
        }
        for (k, arg) in args.iter().enumerate() {
            if FIND_EXEC_FLAGS.contains(&arg.as_str()) {
                if let Some(tok) = words_mutation_token(&args[k + 1..], windows) {
                    return Some(tok);
                }
            }
        }
        return None;
    }
    None
}

fn command_mutation_token(name: &str, args: &[String], windows: bool) -> Option<String> {
    if BARE_MUTATING_COMMANDS.contains(&name)
        || is_python_name(name)
        || (windows && WINDOWS_MUTATING_COMMANDS.contains(&name))
    {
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
        } else {
            arg.strip_prefix("-o").map(|dest| ("-o", dest))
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
    is_protected_rel_path_for(rel, cfg!(windows))
}

fn is_protected_rel_path_for(rel: &Path, windows: bool) -> bool {
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let is = |comp: Option<&String>, want: &str| {
        comp.is_some_and(|c| {
            if windows {
                c.eq_ignore_ascii_case(want)
            } else {
                c == want
            }
        })
    };
    if is(comps.first(), ".aether") {
        return true;
    }
    if is(comps.first(), ".git") {
        return is(comps.get(1), "hooks") || is(comps.get(1), "config");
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
            ("echo x=>out.txt", ">"),
            ("cat a =>b", ">"),
            ("echo x>=out.txt", ">"),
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

    #[test]
    fn windows_basenames_split_both_separators_and_strip_executable_suffixes() {
        for (word, want) in [
            (r"C:\tools\rm.exe", "rm"),
            (r"C:\TOOLS\RM.EXE", "rm"),
            ("C:/tools/rm.exe", "rm"),
            (r"mixed/dir\rm.CMD", "rm"),
            (r"..\bin\rm.bat", "rm"),
            ("rm.com", "rm"),
            ("rm", "rm"),
            ("report.txt", "report.txt"),
            ("CMD.exe", "cmd"),
        ] {
            assert_eq!(command_basename(word, true), want, "{word}");
        }
        assert_eq!(command_basename("/usr/bin/RM", false), "rm");
        assert_eq!(command_basename(r"C:\tools\rm.exe", false), r"c:\tools\rm.exe");
        assert_eq!(command_basename("rm.exe", false), "rm.exe");
    }

    #[test]
    fn windows_paths_shells_and_mutators_are_blocked_in_read_only() {
        for (cmd, tok) in [
            (r"C:\tools\rm.exe x", "rm"),
            (r#""C:\tools\rm.exe" x"#, "rm"),
            (r"'C:\Tools\RM.EXE' x", "rm"),
            (r"C:\tools\rm.cmd x", "rm"),
            (r"C:/tools/rm.exe x", "rm"),
            ("cmd.exe /c dir", "cmd"),
            ("CMD /C echo hi", "cmd"),
            (r"C:\Windows\System32\cmd.exe /c dir", "cmd"),
            ("powershell -NoProfile -Command ls", "powershell"),
            (r#""C:\Program Files\PowerShell\7\pwsh.exe" -c ls"#, "pwsh"),
            ("del x", "del"),
            ("ERASE x", "erase"),
            ("rd /s x", "rd"),
            ("rmdir x", "rmdir"),
            ("ren a b", "ren"),
            ("rename a b", "rename"),
            ("move a b", "move"),
            ("xcopy a b", "xcopy"),
            (r"C:\x\robocopy.exe a b", "robocopy"),
            ("attrib +h x", "attrib"),
            ("icacls . /grant x", "icacls"),
            ("takeown /f x", "takeown"),
            ("reg add HKCU\\x", "reg"),
            ("sc stop svc", "sc"),
            ("net user x", "net"),
            ("schtasks /create", "schtasks"),
            ("wmic process list", "wmic"),
            ("git status && taskkill /f /im x.exe", "taskkill"),
            ("echo $(del x)", "del"),
        ] {
            assert_eq!(
                first_shell_mutation_token_for(cmd, true).as_deref(),
                Some(tok),
                "{cmd}"
            );
        }
    }

    #[test]
    fn windows_read_only_blocks_posix_backslash_escaped_command_names() {
        for (cmd, tok) in [
            (r"r\m -rf x", "rm"),
            (r"g\it commit", "git commit"),
            (r"p\ython -c 1", "python"),
            (r"c\p a b", "cp"),
            (r"C:\tools\rm.exe x", "rm"),
            (r"echo ok && r\m x", "rm"),
            (r"echo $(r\m x)", "rm"),
            (r"sudo r\m x", "rm"),
            (r"m\v a b", "mv"),
        ] {
            assert_eq!(
                first_shell_mutation_token_for(cmd, true).as_deref(),
                Some(tok),
                "{cmd}"
            );
        }
        for cmd in [r"r\m -rf x", r"g\it commit", r"p\ython -c 1", r"c\p a b"] {
            assert!(first_shell_mutation_token_for(cmd, false).is_some(), "{cmd}");
        }
        assert_eq!(first_shell_mutation_token_for(r"C:\tools\rm.exe x", false), None);
        assert_eq!(first_shell_mutation_token_for(r"cat C:\repo\rm.txt", true), None);
    }

    #[test]
    fn protected_components_compare_case_insensitively_only_on_windows() {
        for rel in [
            ".AETHER/x",
            ".Aether",
            ".GIT/HOOKS/pre-commit",
            ".Git/Config",
            ".git/CONFIG",
            ".GIT/hooks",
        ] {
            assert!(is_protected_rel_path_for(Path::new(rel), true), "{rel}");
            assert!(!is_protected_rel_path_for(Path::new(rel), false), "{rel}");
        }
        for rel in [".aether/x", ".git/hooks/pre-commit", ".git/config"] {
            assert!(is_protected_rel_path_for(Path::new(rel), true), "{rel}");
            assert!(is_protected_rel_path_for(Path::new(rel), false), "{rel}");
        }
        for rel in [".git/objects/x", ".github/x", "src/.git/hooks", "aether/x", ".git"] {
            assert!(!is_protected_rel_path_for(Path::new(rel), true), "{rel}");
        }
    }

    #[test]
    fn windows_read_only_still_allows_reads_and_unix_rules_are_unchanged() {
        for cmd in [
            "dir",
            "type a.txt",
            "echo hi 2>&1",
            "git log --oneline -n 5",
            r"findstr /s foo C:\repo\src\main.rs",
            "grep -rn net src",
            "echo del rd sc net reg",
            r"cat C:\repo\file.txt",
            "ls | head -n 5",
        ] {
            assert_eq!(first_shell_mutation_token_for(cmd, true), None, "{cmd}");
        }
        for cmd in ["cmd.exe /c dir", "del x", "net user", "powershell ls"] {
            assert_eq!(first_shell_mutation_token_for(cmd, false), None, "{cmd}");
        }
        assert_eq!(
            first_shell_mutation_token_for(r"C:\tools\rm.exe x", false),
            None
        );
        assert_eq!(first_shell_mutation_token_for("/bin/rm x", false).as_deref(), Some("rm"));
        assert_eq!(first_shell_mutation_token_for("/bin/rm x", true).as_deref(), Some("rm"));
        assert_eq!(first_shell_mutation_token_for("echo x > out", true).as_deref(), Some(">"));
        assert_eq!(
            first_shell_mutation_token_for("echo a\\ b", true),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_gate_blocks_backslash_paths_and_cmd_in_read_only() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        for cmd in [
            r"C:\tools\rm.exe x",
            r#""C:\tools\rm.exe" x"#,
            "cmd.exe /c dir",
            "CMD /C del x",
            "powershell -c ls",
        ] {
            assert!(
                matches!(ro.check_shell(cmd), Err(PolicyError::ReadOnlyViolation(_))),
                "{cmd}"
            );
            assert!(is_mutating_shell_cmd(cmd), "{cmd}");
        }
        assert!(ro.check_shell("type a.txt").is_ok());
        let ww = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        assert!(ww.check_shell(r"C:\tools\rm.exe x").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn read_roots_authorize_reads_only_and_taxonomy_stays_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let refs = root.join("refs");
        let scratch = root.join("scratch");
        let other = root.join("other");
        for d in [&ws, &refs, &scratch, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(refs.join("a.txt"), "x").unwrap();
        for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
            let bare = PolicyGate::new(&ws, policy);
            assert!(matches!(
                bare.resolve_path(refs.to_str().unwrap(), false),
                Err(PolicyError::ReadRootNotAuthorized(_))
            ));
            let gate = PolicyGate::new(&ws, policy)
                .with_operator_roots(vec![refs.clone()], Some(scratch.clone()));
            assert_eq!(gate.resolve_path(refs.to_str().unwrap(), false).unwrap(), refs);
            assert_eq!(gate.resolve_path("../refs/a.txt", false).unwrap(), refs.join("a.txt"));
            assert_eq!(gate.resolve_path(scratch.to_str().unwrap(), false).unwrap(), scratch);
            let outside = gate.resolve_path(other.to_str().unwrap(), false).unwrap_err();
            assert!(matches!(outside, PolicyError::ReadRootNotAuthorized(_)), "{outside}");
            assert!(outside.to_string().starts_with("external read root not authorized:"), "{outside}");
            let write_ref = gate.resolve_path(refs.join("a.txt").to_str().unwrap(), true).unwrap_err();
            assert!(matches!(write_ref, PolicyError::ReadOnlyViolation(_)), "{write_ref}");
            assert!(write_ref.to_string().starts_with("read-only mutation denied:"), "{write_ref}");
        }
        let ww = PolicyGate::new(&ws, SandboxPolicy::WorkspaceWrite)
            .with_operator_roots(vec![refs.clone()], None);
        let escape = ww.resolve_path(other.join("new.txt").to_str().unwrap(), true).unwrap_err();
        assert!(matches!(escape, PolicyError::PathEscape(_)), "{escape}");
        assert!(escape.to_string().starts_with("workspace escape denied:"), "{escape}");
    }

    #[cfg(unix)]
    #[test]
    fn operator_roots_reject_workspace_vault_credentials_and_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let ws = home.join("ws");
        let vault = root.join("vault");
        let refs = root.join("refs");
        let ssh = home.join(".ssh");
        let codex = home.join(".codex");
        let file = root.join("file.txt");
        for d in [&ws, &vault, &refs, &ssh, &codex, &ws.join("sub"), &refs.join("nested")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(&file, "x").unwrap();
        std::fs::write(codex.join("auth.json"), "{}").unwrap();
        let link = root.join("refs-link");
        std::os::unix::fs::symlink(&refs, &link).unwrap();
        let guards = OperatorRootGuards {
            workspace: &ws,
            vault_dir: Some(&vault),
            home: Some(&home),
            disjoint_from: &[],
        };
        let auth = |p: &Path| authorize_operator_root(p, OperatorRootKind::ReadRoot, &guards);
        assert_eq!(auth(&refs).unwrap(), refs);
        assert_eq!(auth(&link).unwrap(), refs);
        for (bad, why) in [
            (ws.join("sub"), "overlaps the workspace"),
            (home.clone(), "overlaps the workspace"),
            (vault.clone(), "credential vault"),
            (ssh.clone(), "protected credential path"),
            (codex.clone(), "protected credential path"),
            (file.clone(), "not a directory"),
            (root.join("missing"), "cannot resolve"),
        ] {
            let err = auth(&bad).unwrap_err();
            assert!(matches!(err, PolicyError::ReadRootNotAuthorized(_)), "{bad:?}: {err}");
            assert!(err.to_string().contains(why), "{bad:?}: {err}");
        }
        let taken = [refs.clone()];
        let scratch_guards = OperatorRootGuards {
            disjoint_from: &taken,
            ..guards
        };
        let err = authorize_operator_root(&refs.join("nested"), OperatorRootKind::WriteScratch, &scratch_guards)
            .unwrap_err();
        assert!(matches!(err, PolicyError::WriteScratchNotAuthorized(_)), "{err}");
        assert!(err.to_string().starts_with("write scratch not authorized:"), "{err}");
    }
}
