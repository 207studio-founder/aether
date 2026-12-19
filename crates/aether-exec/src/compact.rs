use aether_core::{BlobStore, DEFAULT_SPILL_THRESHOLD};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const DEFAULT_FOLD_CHAR_LIMIT: usize = 12_000;
const DEFAULT_FOLD_LINE_LIMIT: usize = 240;
const FOLD_RUN_MIN: usize = 4;
const FOLD_CHAR_LIMIT_ENV: &str = "AETHER_FOLD_MAX_CHARS";
const FOLD_LINE_LIMIT_ENV: &str = "AETHER_FOLD_MAX_LINES";
const HEAD_KEEP_DIVISOR: usize = 3;
const TAIL_KEEP_DIVISOR: usize = 4;

fn parse_positive_limit(raw: Option<&str>, default: usize) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

pub fn fold_char_limit() -> usize {
    parse_positive_limit(
        std::env::var(FOLD_CHAR_LIMIT_ENV).ok().as_deref(),
        DEFAULT_FOLD_CHAR_LIMIT,
    )
}

pub fn fold_line_limit() -> usize {
    parse_positive_limit(
        std::env::var(FOLD_LINE_LIMIT_ENV).ok().as_deref(),
        DEFAULT_FOLD_LINE_LIMIT,
    )
}

fn shell_safe_path_text(path: &Path, windows: bool) -> String {
    let text = path.display().to_string();
    if windows {
        text.replace('\\', "/")
    } else {
        text
    }
}

fn overflow_handle(raw: &[u8]) -> String {
    write_overflow_log(raw)
        .map(|p| shell_safe_path_text(&p, cfg!(windows)))
        .unwrap_or_else(|| "unavailable".to_string())
}

fn heavy_spill_threshold() -> usize {
    parse_positive_limit(
        std::env::var(FOLD_CHAR_LIMIT_ENV).ok().as_deref(),
        DEFAULT_SPILL_THRESHOLD,
    )
}

fn is_unpiped_git_diff(trimmed: &str) -> bool {
    if trimmed.contains('|') {
        return false;
    }
    trimmed == "git diff"
        || trimmed.starts_with("git diff ")
        || (trimmed.starts_with("git ") && trimmed.contains(" diff") && !trimmed.contains("grep"))
}

fn is_exact_audit_command(cmd: &str) -> bool {
    let mut segment_start = true;
    for raw_tok in cmd.split_whitespace() {
        if matches!(raw_tok, "|" | "&&" | "||" | ";") {
            segment_start = true;
            continue;
        }
        let tok = raw_tok.trim_start_matches(['(', '{']);
        let bin = tok.rsplit('/').next().unwrap_or(tok);
        if segment_start {
            if bin.contains('=') && !bin.starts_with('=') {
                continue;
            }
            if matches!(bin, "env" | "command" | "time" | "nice") {
                continue;
            }
            if matches!(
                bin,
                "sed" | "cat" | "nl" | "head" | "tail" | "awk" | "grep" | "rg" | "uniq" | "diff" | "wc"
            ) {
                return true;
            }
            if bin == "git" && (cmd.contains(" diff") || cmd.contains(" show")) {
                return true;
            }
            segment_start = false;
        }
        if raw_tok.ends_with(';') || raw_tok.ends_with('|') {
            segment_start = true;
        }
    }
    false
}

pub fn compact_shell_output(cmd: &str, raw: &[u8], exit_code: i32, blobs: &BlobStore) -> String {
    let trimmed = cmd.trim();
    if raw.len() > heavy_spill_threshold() {
        if !trimmed.contains('|')
            && (trimmed.contains("cargo test")
                || trimmed.contains("cargo check")
                || trimmed.contains("cargo build"))
        {
            let text = String::from_utf8_lossy(raw);
            let handle = overflow_handle(raw);
            return compact_cargo_text(&text, raw.len(), exit_code, &handle);
        }
        if is_unpiped_git_diff(trimmed) {
            let text = String::from_utf8_lossy(raw);
            let handle = overflow_handle(raw);
            return compact_git_diff_text(&text, raw.len(), &handle);
        }
        if !trimmed.contains('|') && (trimmed.starts_with("rg ") || trimmed.contains(" rg ")) {
            let text = String::from_utf8_lossy(raw);
            let handle = overflow_handle(raw);
            return compact_rg_text(&text, raw.len(), &handle);
        }
    }

    let _ = blobs;
    fold_output_with_mode(raw, is_exact_audit_command(trimmed))
}

pub fn fold_output_lossless(raw: &[u8], _blobs: &BlobStore) -> String {
    fold_output_with_mode(raw, false)
}

fn fold_output_with_mode(raw: &[u8], preserve_similar_lines: bool) -> String {
    let raw_text = String::from_utf8_lossy(raw);
    let cleaned = normalize_terminal_frames(&raw_text);
    let lines: Vec<&str> = cleaned.lines().collect();
    if lines.is_empty() {
        return String::new();
    }

    let folded_lines: Vec<String> = if preserve_similar_lines {
        lines.iter().map(|l| (*l).to_string()).collect()
    } else {
        fold_repetitive_runs(&lines)
    };
    let did_inline_fold = !preserve_similar_lines && folded_lines.len() < lines.len();
    let folded_text = folded_lines.join("\n");

    let char_limit = fold_char_limit();
    let line_limit = fold_line_limit();
    if folded_text.len() <= char_limit && folded_lines.len() <= line_limit {
        if did_inline_fold {
            let path_note = overflow_handle(raw);
            return format!(
                "[folded: raw {}B/{} lines -> full output at {path_note}]\n{folded_text}",
                raw.len(),
                lines.len()
            );
        }
        return folded_text;
    }

    let overflow_path = write_overflow_log(raw);
    let anchor_indices = collect_anchor_window(&folded_lines);

    let mut out_lines: Vec<String> = Vec::new();
    let total_folded = folded_lines.len();
    let head_keep = (line_limit / HEAD_KEEP_DIVISOR).max(1);
    let tail_keep = (line_limit / TAIL_KEEP_DIVISOR).max(1);
    let head_end = head_keep.min(total_folded);
    let tail_start = total_folded.saturating_sub(tail_keep).max(head_end);

    let mut emitted: HashSet<usize> = HashSet::new();
    for i in 0..head_end {
        emitted.insert(i);
    }
    for i in anchor_indices {
        emitted.insert(i);
    }
    for i in tail_start..total_folded {
        emitted.insert(i);
    }

    let mut sorted: Vec<usize> = emitted.into_iter().collect();
    sorted.sort_unstable();

    let mut prev: Option<usize> = None;
    for idx in sorted {
        if let Some(p) = prev {
            if idx > p + 1 {
                out_lines.push(format!("  [... {} lines omitted ...]", idx - p - 1));
            }
        }
        out_lines.push(folded_lines[idx].clone());
        prev = Some(idx);
    }

    let mut preview = out_lines.join("\n");
    if preview.len() > char_limit {
        preview = truncate_chars_safe(&preview, char_limit);
    }
    let path_note = overflow_path
        .map(|p| shell_safe_path_text(&p, cfg!(windows)))
        .unwrap_or_else(|| "unavailable".to_string());
    format!(
        "[folded: raw {}B/{} lines -> full output at {path_note}]\n{preview}",
        raw.len(),
        lines.len()
    )
}

fn write_overflow_log(raw: &[u8]) -> Option<PathBuf> {
    let hash = blake3::hash(raw).to_hex().to_string();
    let dir = std::env::temp_dir().join("aether-out");
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let target = dir.join(format!("{}.log", &hash[..12]));
    if target.exists() {
        return Some(target);
    }
    let tmp = dir.join(format!(".tmp-{}.log", Uuid::new_v4()));
    let Ok(mut f) = File::create(&tmp) else {
        return None;
    };
    if f.write_all(raw).is_err() || f.sync_all().is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    Some(target)
}

fn normalize_terminal_frames(input: &str) -> String {
    let stripped = strip_ansi(input);
    let mut out = Vec::new();
    for raw_line in stripped.split('\n') {
        let clean = if raw_line.contains('\r') {
            raw_line
                .split('\r')
                .rfind(|seg| !seg.is_empty())
                .unwrap_or("")
        } else {
            raw_line
        };
        out.push(clean);
    }
    out.join("\n")
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc.is_ascii_alphabetic() || nc == '@' || nc == '`' {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn is_diagnostic_anchor(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("failed")
        || lower.contains("traceback")
        || lower.contains("assertion")
        || lower.contains("panic")
        || lower.contains("exception")
        || lower.contains("fatal")
        || lower.contains("reward")
        || lower.contains("exit=")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("@@ ")
}

fn collect_anchor_window(lines: &[String]) -> Vec<usize> {
    let mut indices = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if is_diagnostic_anchor(line) {
            let start = idx.saturating_sub(2);
            let end = (idx + 3).min(lines.len());
            for j in start..end {
                indices.push(j);
            }
        }
    }
    indices
}

fn structural_template(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_digits = false;
    for ch in line.trim().chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
                in_digits = true;
            }
        } else {
            in_digits = false;
            out.push(ch);
        }
    }
    out
}

fn fold_repetitive_runs(lines: &[&str]) -> Vec<String> {
    let templates: Vec<String> = lines.iter().map(|l| structural_template(l)).collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let tpl = &templates[i];
        let mut j = i + 1;
        if !is_diagnostic_anchor(lines[i]) && !tpl.is_empty() {
            while j < lines.len() && !is_diagnostic_anchor(lines[j]) && templates[j] == *tpl {
                j += 1;
            }
        }
        let run_len = j - i;
        if run_len >= FOLD_RUN_MIN {
            out.push(lines[i].to_string());
            out.push(format!("  [... ×{} similar lines folded ...]", run_len - 2));
            out.push(lines[j - 1].to_string());
        } else {
            for line in &lines[i..j] {
                out.push((*line).to_string());
            }
        }
        i = j;
    }
    out
}

fn truncate_chars_safe(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... truncated at {}B ...]", &s[..end], end)
}

pub fn compact_cargo_text(text: &str, total_bytes: usize, exit_code: i32, handle: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut keep = Vec::new();
    let mut i = 0usize;
    let mut summaries = Vec::new();
    let mut failure_mode = false;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if trimmed.starts_with("error[") || trimmed.starts_with("error:") {
            keep.push(line.to_string());
            for j in 1..=3 {
                if i + j < lines.len() {
                    keep.push(lines[i + j].to_string());
                }
            }
            i += 4;
            continue;
        }
        if trimmed.starts_with("---- ") && trimmed.ends_with(" ----") {
            failure_mode = true;
            keep.push(line.to_string());
            i += 1;
            continue;
        }
        if failure_mode {
            if trimmed.is_empty() || trimmed.starts_with("failures:") {
                failure_mode = false;
            } else {
                keep.push(line.to_string());
            }
        }
        if trimmed.starts_with("test result:") || trimmed.starts_with("Finished ") {
            summaries.push(line.to_string());
        }
        if trimmed.starts_with("FAILED") || trimmed.contains("... FAILED") {
            keep.push(line.to_string());
        }
        i += 1;
    }

    let mut out = format!(
        "[cargo compacted: exit={exit_code}, raw={total_bytes}B/{} lines -> {handle}]\n",
        lines.len()
    );
    for s in summaries {
        out.push_str(&s);
        out.push('\n');
    }
    if keep.is_empty() {
        for tail in lines
            .iter()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            out.push_str(tail);
            out.push('\n');
        }
    } else {
        for k in keep.into_iter().take(60) {
            out.push_str(&k);
            out.push('\n');
        }
    }
    out
}

pub fn compact_git_diff_text(text: &str, total_bytes: usize, handle: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut files = Vec::new();
    let mut hunks = Vec::new();
    let mut cur_file = String::new();
    let mut add = 0usize;
    let mut del = 0usize;

    for line in &lines {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if !cur_file.is_empty() {
                files.push(format!("{cur_file} (+{add}/-{del})"));
            }
            cur_file = rest.split_whitespace().last().unwrap_or(rest).to_string();
            add = 0;
            del = 0;
        } else if line.starts_with("@@ ") {
            hunks.push(format!("{cur_file}: {line}"));
        } else if line.starts_with('+') && !line.starts_with("+++") {
            add += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            del += 1;
        }
    }
    if !cur_file.is_empty() {
        files.push(format!("{cur_file} (+{add}/-{del})"));
    }

    let mut out = format!(
        "[git diff compacted: {} files, raw={total_bytes}B/{} lines -> {handle}]\n",
        files.len(),
        lines.len()
    );
    for f in files.into_iter().take(40) {
        out.push_str(&format!("- {f}\n"));
    }
    for h in hunks.into_iter().take(30) {
        out.push_str(&format!("  {h}\n"));
    }
    out
}

pub fn compact_rg_text(text: &str, total_bytes: usize, handle: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in &lines {
        let mut parts = line.splitn(3, ':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(file), Some(lno), Some(body)) if lno.chars().all(|c| c.is_ascii_digit()) => {
                by_file
                    .entry(file.to_string())
                    .or_default()
                    .push(format!("{lno}:{}", body.trim()));
            }
            _ => {
                by_file
                    .entry("_other".to_string())
                    .or_default()
                    .push((*line).to_string());
            }
        }
    }

    let mut out = format!(
        "[rg compacted: {} files, {} matches, raw={total_bytes}B -> {handle}]\n",
        by_file.len(),
        lines.len()
    );
    for (file, matches) in by_file.into_iter().take(30) {
        out.push_str(&format!("{file} ({} hits):\n", matches.len()));
        for m in matches.into_iter().take(5) {
            out.push_str(&format!("  {m}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::tempdir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::set_var(key, val);
            Self { key, prev }
        }
    }

    impl EnvGuard {
        fn clear(key: &'static str) -> Self {
            let prev = std::env::var(key).ok();
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn distinct_rows(count: usize) -> String {
        (0..count)
            .map(|i| {
                let a = (b'a' + (i / 26) as u8) as char;
                let b = (b'a' + (i % 26) as u8) as char;
                format!("row_{a}{b}_payload\n")
            })
            .collect()
    }

    fn header_path(out: &str) -> PathBuf {
        let first = out.lines().next().unwrap();
        let after = first.split("-> ").nth(1).unwrap();
        PathBuf::from(after.trim_end_matches(']'))
    }

    #[test]
    fn parse_positive_limit_ignores_zero_and_invalid_values() {
        assert_eq!(parse_positive_limit(None, 240), 240);
        assert_eq!(parse_positive_limit(Some("0"), 240), 240);
        assert_eq!(parse_positive_limit(Some("abc"), 240), 240);
        assert_eq!(parse_positive_limit(Some("-5"), 240), 240);
        assert_eq!(parse_positive_limit(Some(" 37 "), 240), 37);
    }

    #[test]
    fn fold_env_overrides_change_line_and_char_limits() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _clear_lines = EnvGuard::clear("AETHER_FOLD_MAX_LINES");
        let _clear_chars = EnvGuard::clear("AETHER_FOLD_MAX_CHARS");
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path()).unwrap();
        let raw = distinct_rows(40);

        let unfolded = fold_output_lossless(raw.as_bytes(), &blobs);
        assert!(!unfolded.contains("[folded:"), "{unfolded}");
        assert_eq!(unfolded.lines().count(), 40);

        {
            let _lines = EnvGuard::set("AETHER_FOLD_MAX_LINES", "12");
            assert_eq!(fold_line_limit(), 12);
            let folded = fold_output_lossless(raw.as_bytes(), &blobs);
            assert!(folded.starts_with("[folded:"), "{folded}");
            assert!(folded.contains("full output at"), "{folded}");
            assert!(folded.contains("row_aa_payload"));
            assert!(folded.contains("row_ad_payload"));
            assert!(!folded.contains("row_ae_payload"), "{folded}");
            assert!(!folded.contains("row_at_payload"), "{folded}");
            assert!(!folded.contains("row_bk_payload"), "{folded}");
            assert!(folded.contains("row_bl_payload"));
            assert!(folded.contains("row_bn_payload"));
            assert!(folded.contains("lines omitted"));
            let path = header_path(&folded.replace("full output at ", ""));
            assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());
        }

        {
            let _chars = EnvGuard::set("AETHER_FOLD_MAX_CHARS", "100");
            assert_eq!(fold_char_limit(), 100);
            let folded = fold_output_lossless(raw.as_bytes(), &blobs);
            assert!(folded.starts_with("[folded:"), "{folded}");
        }

        {
            let _zero_lines = EnvGuard::set("AETHER_FOLD_MAX_LINES", "0");
            let _bad_chars = EnvGuard::set("AETHER_FOLD_MAX_CHARS", "not-a-number");
            assert_eq!(fold_line_limit(), DEFAULT_FOLD_LINE_LIMIT);
            assert_eq!(fold_char_limit(), DEFAULT_FOLD_CHAR_LIMIT);
            let still_unfolded = fold_output_lossless(raw.as_bytes(), &blobs);
            assert!(!still_unfolded.contains("[folded:"), "{still_unfolded}");
        }

        assert_eq!(fold_line_limit(), DEFAULT_FOLD_LINE_LIMIT);
        assert_eq!(fold_char_limit(), DEFAULT_FOLD_CHAR_LIMIT);
    }

    #[test]
    fn heavy_compactors_point_at_real_overflow_file_instead_of_blob_handle() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path()).unwrap();
        let unique = Uuid::new_v4();

        let mut cargo_raw = String::new();
        for i in 0..120 {
            cargo_raw.push_str(&format!("   Compiling dep_{i} v0.1.0 {unique}\n"));
        }
        cargo_raw.push_str("error[E0425]: cannot find value `foo` in this scope\n");

        let mut diff_raw =
            format!("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,2 +1,2 @@ {unique}\n");
        for i in 0..150 {
            diff_raw.push_str(&format!("-old_{i}();\n+new_{i}();\n"));
        }

        let mut rg_raw = String::new();
        for i in 0..120 {
            rg_raw.push_str(&format!("src/a.rs:{i}:match body {unique}\n"));
        }

        for (cmd, raw) in [
            ("cargo test", &cargo_raw),
            ("git diff", &diff_raw),
            ("rg match src", &rg_raw),
        ] {
            assert!(raw.len() > DEFAULT_SPILL_THRESHOLD, "{cmd}");
            let out = compact_shell_output(cmd, raw.as_bytes(), 101, &blobs);
            assert!(!out.contains("blob://"), "{cmd}: {out}");
            assert!(out.contains("compacted:"), "{cmd}: {out}");
            let path = header_path(&out);
            assert!(
                path.to_string_lossy().contains("aether-out"),
                "{cmd}: {out}"
            );
            assert!(path.is_absolute(), "{cmd}: {out}");
            assert_eq!(fs::read(&path).unwrap(), raw.as_bytes(), "{cmd}");
        }

        let piped_diff = compact_shell_output("git diff | nl -ba", diff_raw.as_bytes(), 0, &blobs);
        assert!(!piped_diff.contains("[compacted:"), "{piped_diff}");
        let grep_diff = compact_shell_output("grep 'git diff' src/a.rs", diff_raw.as_bytes(), 0, &blobs);
        assert!(!grep_diff.contains("[compacted:"), "{grep_diff}");
    }

    #[test]
    fn exact_audit_reads_and_diffs_never_fold_similar_lines_and_folded_runs_always_emit_log_path() {
        let dir = tempdir().unwrap();
        let blobs = BlobStore::new(dir.path()).unwrap();

        let braces = "fn demo() {\n    if a {\n        if b {\n            x();\n        }\n        }\n        }\n        }\n    }\n}\n";
        for cmd in [
            "sed -n '1,20p' src/lib.rs",
            "cat src/lib.rs",
            "git diff src/lib.rs | sed -n '1,40p'",
            "git show HEAD -- src/lib.rs",
            "sort list.txt | uniq -c",
        ] {
            let out = compact_shell_output(cmd, braces.as_bytes(), 0, &blobs);
            assert!(!out.contains("similar lines folded"), "{cmd}:\n{out}");
            assert_eq!(out, braces.trim_end_matches('\n'), "{cmd}");
        }

        let mut noisy = String::new();
        for i in 1..=10 {
            noisy.push_str(&format!("   Compiling crate_{i} v0.1.{i}\n"));
        }
        let folded = compact_shell_output("cargo check", noisy.as_bytes(), 0, &blobs);
        assert!(folded.contains("similar lines folded"), "{folded}");
        assert!(folded.contains("full output at "), "{folded}");
        let path = header_path(&folded.replace("full output at ", ""));
        assert_eq!(fs::read(&path).unwrap(), noisy.as_bytes());
    }

    #[test]
    fn fold_header_paths_use_forward_slashes_only_on_windows() {
        let win = Path::new(r"C:\Users\dev\AppData\Local\Temp\aether-out\abc123.log");
        assert_eq!(
            shell_safe_path_text(win, true),
            "C:/Users/dev/AppData/Local/Temp/aether-out/abc123.log"
        );
        assert_eq!(shell_safe_path_text(win, false), win.display().to_string());
        let unix = Path::new("/tmp/aether-out/abc123.log");
        assert_eq!(shell_safe_path_text(unix, true), "/tmp/aether-out/abc123.log");
        assert_eq!(shell_safe_path_text(unix, false), "/tmp/aether-out/abc123.log");
    }
}
