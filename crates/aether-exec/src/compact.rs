use aether_core::{BlobStore, DEFAULT_SPILL_THRESHOLD};
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
const LINE_CAP_DIVISOR: usize = 4;
const CARGO_BLOCK_MAX: usize = 40;
const DIET_RUN_MIN: usize = 3;
const OVERFLOW_HEADER_PREFIXES: [&str; 4] = [
    "[folded: ",
    "[cargo compacted: ",
    "[git diff compacted: ",
    "[rg compacted: ",
];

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
    fold_output_with_limits(raw, preserve_similar_lines, fold_char_limit(), fold_line_limit())
}

fn fold_output_with_limits(
    raw: &[u8],
    preserve_similar_lines: bool,
    char_limit: usize,
    line_limit: usize,
) -> String {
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

    let mut preview = render_selection(&folded_lines, &sorted, usize::MAX);
    if preview.len() > char_limit {
        preview = fit_selection_to_budget(&folded_lines, &sorted, head_end, tail_start, char_limit);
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

pub fn is_diagnostic_anchor(line: &str) -> bool {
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

fn omitted_marker(count: usize) -> String {
    format!("  [... {count} lines omitted ...]")
}

fn cap_line(line: &str, cap: usize) -> String {
    if line.len() <= cap {
        return line.to_string();
    }
    let mut end = cap;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{} [... +{}B truncated ...]", &line[..end], line.len() - end)
}

fn render_selection(lines: &[String], kept: &[usize], line_cap: usize) -> String {
    let mut out: Vec<String> = Vec::with_capacity(kept.len());
    let mut prev: Option<usize> = None;
    for &idx in kept {
        if let Some(p) = prev {
            if idx > p + 1 {
                out.push(omitted_marker(idx - p - 1));
            }
        }
        out.push(cap_line(&lines[idx], line_cap));
        prev = Some(idx);
    }
    out.join("\n")
}

fn gap_cost(left: Option<usize>, right: Option<usize>) -> usize {
    match (left, right) {
        (Some(a), Some(b)) if b > a + 1 => omitted_marker(b - a - 1).len() + 1,
        _ => 0,
    }
}

fn try_keep(kept: &mut BTreeSet<usize>, used: &mut usize, idx: usize, cost: usize, limit: usize) -> bool {
    let prev = kept.range(..idx).next_back().copied();
    let next = kept.range(idx + 1..).next().copied();
    let total = (*used + cost + gap_cost(prev, Some(idx)) + gap_cost(Some(idx), next))
        .saturating_sub(gap_cost(prev, next));
    if total > limit {
        return false;
    }
    *used = total;
    kept.insert(idx);
    true
}

fn fit_selection_to_budget(
    lines: &[String],
    selected: &[usize],
    head_end: usize,
    tail_start: usize,
    char_limit: usize,
) -> String {
    let line_cap = (char_limit / LINE_CAP_DIVISOR).max(1);
    let cost = |idx: usize| cap_line(&lines[idx], line_cap).len() + 1;
    let (anchors, rest): (Vec<usize>, Vec<usize>) = selected
        .iter()
        .partition(|&&idx| is_diagnostic_anchor(&lines[idx]));
    let mut kept: BTreeSet<usize> = BTreeSet::new();
    let mut used = 0usize;
    let mut elided = 0usize;
    for &idx in &anchors {
        if !try_keep(&mut kept, &mut used, idx, cost(idx), char_limit) {
            elided += 1;
        }
    }
    for &idx in rest.iter().rev().filter(|&&idx| idx >= tail_start) {
        if !try_keep(&mut kept, &mut used, idx, cost(idx), char_limit) {
            break;
        }
    }
    for &idx in rest.iter().filter(|&&idx| idx < head_end) {
        if !try_keep(&mut kept, &mut used, idx, cost(idx), char_limit) {
            break;
        }
    }
    for &idx in rest.iter().filter(|&&idx| idx >= head_end && idx < tail_start) {
        try_keep(&mut kept, &mut used, idx, cost(idx), char_limit);
    }
    let order: Vec<usize> = kept.into_iter().collect();
    let mut out = render_selection(lines, &order, line_cap);
    if elided > 0 {
        out.push_str(&format!(
            "\n  [... {elided} more diagnostic lines exceed the {char_limit}-char budget; read them in the full output ...]"
        ));
    }
    out
}

fn is_cargo_item_start(trimmed: &str) -> bool {
    trimmed.starts_with("error")
        || trimmed.starts_with("warning")
        || trimmed.starts_with("test ")
        || trimmed.starts_with("---- ")
        || trimmed.starts_with("failures:")
        || trimmed.starts_with("For more information")
        || progress_kind(trimmed).is_some()
}

fn budget_cargo_keep(keep: Vec<String>, budget: usize) -> (Vec<String>, usize) {
    let mut chosen = vec![false; keep.len()];
    let mut used = 0usize;
    let mut dropped = 0usize;
    let diagnostics_first = (0..keep.len())
        .filter(|&i| is_diagnostic_anchor(&keep[i]))
        .chain((0..keep.len()).filter(|&i| !is_diagnostic_anchor(&keep[i])));
    for i in diagnostics_first {
        let cost = keep[i].len() + 1;
        if used + cost > budget {
            dropped += 1;
            continue;
        }
        used += cost;
        chosen[i] = true;
    }
    let kept = keep
        .into_iter()
        .zip(chosen)
        .filter_map(|(line, keep_it)| keep_it.then_some(line))
        .collect();
    (kept, dropped)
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
            let mut j = i + 1;
            while j < lines.len()
                && j - i <= CARGO_BLOCK_MAX
                && !lines[j].trim().is_empty()
                && !is_cargo_item_start(lines[j].trim_start())
            {
                keep.push(lines[j].to_string());
                j += 1;
            }
            i = j;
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
        let (kept, dropped) = budget_cargo_keep(keep, fold_char_limit());
        for k in kept {
            out.push_str(&k);
            out.push('\n');
        }
        if dropped > 0 {
            out.push_str(&format!("[... {dropped} more lines -> {handle}]\n"));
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

const FILE_READERS: [&str; 13] = [
    "sed", "cat", "nl", "head", "tail", "awk", "grep", "rg", "uniq", "diff", "wc", "less", "bat",
];
const SEGMENT_PRELUDES: [&str; 5] = ["cd", "pushd", "export", "set", "source"];

fn leads_with_file_reader(cmd: &str) -> bool {
    let mut segment_start = true;
    let mut tokens = cmd.split_whitespace();
    while let Some(raw_tok) = tokens.next() {
        if matches!(raw_tok, "|" | "&&" | "||" | ";") {
            segment_start = true;
            continue;
        }
        if segment_start {
            let tok = raw_tok.trim_start_matches(['(', '{']).trim_end_matches(';');
            let bin = tok.rsplit('/').next().unwrap_or(tok);
            let is_prefix = bin.is_empty()
                || (bin.contains('=') && !bin.starts_with('='))
                || matches!(bin, "env" | "command" | "time" | "nice");
            if !is_prefix {
                if bin == "git" {
                    return tokens.next().is_some_and(|sub| matches!(sub, "show" | "diff"));
                }
                if !SEGMENT_PRELUDES.contains(&bin) {
                    return FILE_READERS.contains(&bin);
                }
                segment_start = false;
            }
        }
        if raw_tok.ends_with(';') {
            segment_start = true;
        }
    }
    false
}

fn is_version_token(word: &str) -> bool {
    word.strip_prefix('v')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

fn is_cmake_progress(t: &str) -> bool {
    t.starts_with('[')
        && ["%] Building ", "%] Linking ", "%] Built target ", "%] Scanning dependencies"]
            .iter()
            .any(|marker| t.contains(marker))
}

fn is_pytest_progress(words: &[&str], t: &str) -> bool {
    let dots = words.get(1).copied().unwrap_or_default();
    words.len() >= 3
        && t.ends_with("%]")
        && !dots.is_empty()
        && dots.chars().all(|c| matches!(c, '.' | 's' | 'x'))
}

fn progress_kind(line: &str) -> Option<&'static str> {
    let t = line.trim();
    let words: Vec<&str> = t.split_whitespace().take(4).collect();
    let first = *words.first()?;
    let second = words.get(1).copied().unwrap_or_default();
    let versioned = words.get(2).is_some_and(|w| is_version_token(w));
    let kind = match first {
        "Compiling" if versioned => "Compiling",
        "Checking" if versioned => "Checking",
        "Downloaded" if versioned => "Downloaded",
        "Fresh" if versioned => "Fresh",
        "Documenting" if versioned => "Documenting",
        "Running" if t.contains("unittests ") || t.contains("(target") => "Running",
        "Doc-tests" if words.len() == 2 => "Doc-tests",
        "Blocking" if t.starts_with("Blocking waiting for file lock") => "Blocking",
        "Downloading" if t.starts_with("Downloading crates") || t.ends_with(" MB)") || t.ends_with(" kB)") => {
            "Downloading"
        }
        "Updating" if t.ends_with(" index") => "Updating",
        "running"
            if words.len() == 3
                && second.bytes().all(|b| b.is_ascii_digit())
                && matches!(words[2], "test" | "tests") =>
        {
            "running"
        }
        "test" if t.ends_with(" ... ok") || t.ends_with(" ... ignored") || t.contains(" ... ignored, ") => {
            "test ok"
        }
        "===" if matches!(second, "RUN" | "PAUSE" | "CONT") => "=== RUN",
        "---" if matches!(second, "PASS:" | "SKIP:") => "--- PASS",
        "PASS" if words.len() >= 2 => "PASS",
        "✓" | "✔" | "√" => "✓",
        "Collecting" => "pip",
        "Requirement" if second == "already" => "pip",
        "Using" if second == "cached" => "pip",
        _ if first.starts_with("make") && matches!(second, "Entering" | "Leaving") => "make",
        _ if is_cmake_progress(t) => "cmake",
        _ if is_pytest_progress(&words, t) => "pytest",
        _ if t.contains("::")
            && t.contains(" PASSED")
            && !t.contains("FAILED")
            && !t.contains("ERROR") =>
        {
            "PASSED"
        }
        _ => return None,
    };
    Some(kind)
}

fn similar_fold_count(line: &str) -> Option<usize> {
    line.trim()
        .strip_prefix("[... ×")?
        .strip_suffix(" similar lines folded ...]")?
        .parse()
        .ok()
}

fn fold_progress_runs(lines: &[&str]) -> (Vec<String>, usize) {
    let kinds: Vec<Option<&'static str>> = lines.iter().map(|l| progress_kind(l)).collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut folded = 0usize;
    let mut i = 0usize;
    while i < lines.len() {
        if kinds[i].is_none() {
            out.push(lines[i].to_string());
            i += 1;
            continue;
        }
        let mut end = i;
        let mut j = i + 1;
        while j < lines.len() {
            if kinds[j].is_some() {
                end = j;
            } else if !lines[j].trim().is_empty() && similar_fold_count(lines[j]).is_none() {
                break;
            }
            j += 1;
        }
        let mut counts: Vec<(&'static str, usize)> = Vec::new();
        let mut last_kind: Option<&'static str> = None;
        for idx in i..=end {
            let (kind, n) = match (kinds[idx], last_kind, similar_fold_count(lines[idx])) {
                (Some(kind), _, _) => (kind, 1),
                (None, Some(kind), Some(n)) => (kind, n),
                _ => continue,
            };
            last_kind = Some(kind);
            match counts.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, total)) => *total += n,
                None => counts.push((kind, n)),
            }
        }
        let progress: usize = counts.iter().map(|(_, n)| n).sum();
        if progress >= DIET_RUN_MIN {
            let summary = counts
                .iter()
                .map(|(kind, n)| format!("{kind} ×{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!("  [... {progress} progress lines folded: {summary} ...]"));
            folded += progress;
        } else {
            out.extend(lines[i..=end].iter().map(|l| (*l).to_string()));
        }
        i = end + 1;
    }
    (out, folded)
}

pub fn overflow_path_in_header(output: &str) -> Option<&str> {
    output.lines().take(2).find_map(|line| {
        if !OVERFLOW_HEADER_PREFIXES.iter().any(|p| line.starts_with(p)) {
            return None;
        }
        let tail = line.rsplit_once("-> ")?.1.strip_suffix(']')?;
        let path = tail.strip_prefix("full output at ").unwrap_or(tail);
        (path != "unavailable").then_some(path)
    })
}

pub fn output_log_path(output: &str) -> String {
    match overflow_path_in_header(output) {
        Some(path) => path.to_string(),
        None => overflow_handle(output.as_bytes()),
    }
}

pub fn diet_tool_output(cmd: &str, output: &str) -> String {
    if leads_with_file_reader(cmd) {
        return output.to_string();
    }
    let lines: Vec<&str> = output.lines().collect();
    let (mut dieted, folded) = fold_progress_runs(&lines);
    if folded == 0 {
        return output.to_string();
    }
    if overflow_path_in_header(output).is_none() {
        let at = usize::from(lines.first().is_some_and(|l| l.starts_with("[exit=")));
        dieted.insert(
            at,
            format!(
                "[folded: {folded} build/test progress lines -> full output at {}]",
                overflow_handle(output.as_bytes())
            ),
        );
    }
    dieted.join("\n")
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

    fn noisy_build_output(unique: &Uuid) -> (String, Vec<String>) {
        let mut out = String::new();
        for i in 0..60 {
            out.push_str(&format!("   Compiling dep_{i} v0.{i}.1 ({unique})\n"));
        }
        out.push_str("   Compiling thiserror v1.0.69\n");
        let errors = vec![
            "error[E0425]: cannot find value `foo` in this scope".to_string(),
            " --> src/lib.rs:12:5".to_string(),
            "warning: unused import: `std::fmt`".to_string(),
            "test parser::rejects_bad_input ... FAILED".to_string(),
            "thread 'parser::rejects_bad_input' panicked at src/parser.rs:40:9:".to_string(),
            "assertion `left == right` failed".to_string(),
            "test result: FAILED. 120 passed; 1 failed; 0 ignored".to_string(),
            "error: test failed, to rerun pass `--lib`".to_string(),
        ];
        out.push_str(&format!("{}\n{}\n{}\n", errors[0], errors[1], errors[2]));
        out.push_str("    Finished `test` profile [unoptimized] target(s) in 3.2s\n");
        out.push_str("     Running unittests src/lib.rs (target/debug/deps/demo-0123)\n\nrunning 121 tests\n");
        for i in 0..120 {
            out.push_str(&format!("test parser::case_{i}_error_path ... ok\n"));
        }
        for line in &errors[3..] {
            out.push_str(line);
            out.push('\n');
        }
        (out, errors)
    }

    #[test]
    fn diet_folds_build_and_test_progress_but_keeps_every_error_line_verbatim() {
        let unique = Uuid::new_v4();
        let (raw, errors) = noisy_build_output(&unique);
        let shaped = format!("[exit=101, 3200ms]\n{}", raw.trim_end());
        let dieted = diet_tool_output("cargo test 2>&1 | tail -n 400", &shaped);
        let lines: Vec<&str> = dieted.lines().collect();
        assert_eq!(lines[0], "[exit=101, 3200ms]");
        assert!(lines[1].starts_with("[folded: 183 build/test progress lines -> full output at "), "{}", lines[1]);
        for line in &errors {
            assert!(lines.contains(&line.as_str()), "missing {line:?} in\n{dieted}");
        }
        assert!(lines.contains(&"    Finished `test` profile [unoptimized] target(s) in 3.2s"));
        assert!(dieted.contains("  [... 61 progress lines folded: Compiling ×61 ...]"), "{dieted}");
        assert!(dieted.contains("  [... 122 progress lines folded: Running ×1, running ×1, test ok ×120 ...]"), "{dieted}");
        assert!(!dieted.contains("case_7_error_path"));
        assert!(lines.len() < 20, "{dieted}");
        let path = PathBuf::from(overflow_path_in_header(&dieted).unwrap());
        assert!(path.is_absolute());
        assert_eq!(fs::read_to_string(&path).unwrap(), shaped);
        assert_eq!(output_log_path(&dieted), path.display().to_string());
    }

    #[test]
    fn diet_leaves_file_reads_short_runs_and_plain_output_untouched() {
        let unique = Uuid::new_v4();
        let (raw, _) = noisy_build_output(&unique);
        for cmd in [
            "cat build.log",
            "sed -n '1,400p' fixtures/cargo.txt",
            "cd crates/demo && tail -n 300 out.log",
            "FOO=1 grep -n ok build.log",
            "git show HEAD:build.log",
        ] {
            assert_eq!(diet_tool_output(cmd, &raw), raw, "{cmd}");
        }
        for cmd in ["cargo test", "cd crates/demo && cargo test 2>&1 | tail -n 300", "make -j8", "git log -n 400"] {
            assert_ne!(diet_tool_output(cmd, &raw), raw, "{cmd}");
        }
        let short = "   Compiling a v0.1.0\n   Compiling b v0.1.0\nerror: boom";
        assert_eq!(diet_tool_output("cargo build", short), short);
        let plain = "alpha\nbeta\ngamma";
        assert_eq!(diet_tool_output("ls", plain), plain);
    }

    #[test]
    fn diet_reuses_an_existing_overflow_header_instead_of_adding_one() {
        let mut shaped = String::from("[exit=2, 9ms]\n[folded: raw 99B/40 lines -> full output at /tmp/aether-out/abc123.log]\n");
        for i in 0..5 {
            shaped.push_str(&format!("=== RUN   TestCase{i}\n--- PASS: TestCase{i} (0.00s)\n"));
        }
        shaped.push_str("--- FAIL: TestBroken (0.01s)\nFAIL\texample.com/demo\t0.2s");
        let dieted = diet_tool_output("go test ./... -v", &shaped);
        let lines: Vec<&str> = dieted.lines().collect();
        assert_eq!(lines[0], "[exit=2, 9ms]");
        assert!(lines[1].starts_with("[folded: raw 99B/40 lines"));
        assert_eq!(lines[2], "  [... 10 progress lines folded: === RUN ×5, --- PASS ×5 ...]");
        assert_eq!(&lines[3..], ["--- FAIL: TestBroken (0.01s)", "FAIL\texample.com/demo\t0.2s"]);
        assert_eq!(overflow_path_in_header(&dieted), Some("/tmp/aether-out/abc123.log"));
        assert_eq!(overflow_path_in_header("[cargo compacted: exit=0, raw=1B/1 lines -> /x/y.log]\nok"), Some("/x/y.log"));
        assert_eq!(overflow_path_in_header("[folded: raw 1B/1 lines -> full output at unavailable]"), None);
        assert_eq!(overflow_path_in_header("plain\n[folded: x -> full output at /late.log]"), Some("/late.log"));
        assert_eq!(overflow_path_in_header("a\nb\n[folded: x -> full output at /too-late.log]"), None);
    }

    #[test]
    fn diet_absorbs_similar_line_markers_only_inside_progress_runs() {
        let shaped = "   Compiling dep_0 v0.1.0\n  [... ×298 similar lines folded ...]\n   Compiling dep_299 v0.1.299\nerror[E0599]: boom\nrow 1\n  [... ×5 similar lines folded ...]\nrow 7";
        let dieted = diet_tool_output("cargo build", shaped);
        let lines: Vec<&str> = dieted.lines().collect();
        assert!(lines[0].starts_with("[folded: 300 build/test progress lines -> full output at "), "{dieted}");
        assert_eq!(
            &lines[1..],
            [
                "  [... 300 progress lines folded: Compiling ×300 ...]",
                "error[E0599]: boom",
                "row 1",
                "  [... ×5 similar lines folded ...]",
                "row 7"
            ]
        );
        assert_eq!(similar_fold_count("  [... ×12 similar lines folded ...]"), Some(12));
        assert_eq!(similar_fold_count("  [... 12 lines omitted ...]"), None);
    }

    #[test]
    fn progress_classifier_only_matches_strict_noise_shapes() {
        for noisy in [
            "   Compiling serde v1.0.200",
            "    Checking error-chain v0.12.4 (/ws/vendor/error-chain)",
            "   Downloaded thiserror-impl v1.0.69",
            "  Downloading crates ...",
            "    Blocking waiting for file lock on build directory",
            "     Running tests/e2e.rs (target/debug/deps/e2e-1234)",
            "   Doc-tests demo",
            "running 12 tests",
            "test handles_error_case ... ok",
            "test slow_path ... ignored",
            "=== RUN   TestParse",
            "--- PASS: TestParseError (0.00s)",
            "PASS src/app.test.js (1.2 s)",
            "✓ renders error banner (4 ms)",
            "make[2]: Entering directory '/src/errors'",
            "[ 45%] Building CXX object src/error.cpp.o",
            "tests/test_api.py::test_error_page PASSED [ 50%]",
            "tests/test_api.py ....s.  [ 60%]",
            "Requirement already satisfied: requests in ./venv",
        ] {
            assert!(progress_kind(noisy).is_some(), "{noisy}");
        }
        for kept in [
            "error[E0308]: mismatched types",
            "   Compiling",
            "Compiling the report now",
            "test it ... FAILED",
            "test result: ok. 12 passed; 0 failed",
            "--- FAIL: TestParse (0.00s)",
            "PASS",
            "FAIL src/app.test.js",
            "tests/test_api.py::test_x FAILED [ 50%]",
            "tests/test_api.py ..F.  [ 60%]",
            "warning: unused variable `x`",
            "    Finished `dev` profile in 1.0s",
            "",
        ] {
            assert!(progress_kind(kept).is_none(), "{kept}");
        }
    }

    #[test]
    fn over_budget_fold_keeps_head_error_lines_and_tail_instead_of_truncating() {
        let unique = Uuid::new_v4();
        let pad = "x".repeat(90);
        let mut raw = format!("HEAD_FIRST {unique}\n");
        let mut errors = Vec::new();
        for i in 0..600 {
            if i % 100 == 50 {
                let line = format!("error: failure number {i} in module_{i}");
                raw.push_str(&line);
                raw.push('\n');
                errors.push(line);
            } else {
                raw.push_str(&format!("row {i} {pad}\n"));
            }
        }
        raw.push_str("TAIL_LAST summary line");
        let out = fold_output_with_limits(raw.as_bytes(), false, 4000, 60);
        let body = out.split_once('\n').unwrap().1;
        assert!(body.len() <= 4000, "{}", body.len());
        assert!(body.starts_with(&format!("HEAD_FIRST {unique}")), "{body}");
        assert!(body.ends_with("TAIL_LAST summary line"), "{body}");
        for line in &errors {
            assert!(body.lines().any(|l| l == line), "missing {line}");
        }
        assert!(!body.contains("truncated at"));
        let path = header_path(&out.replace("full output at ", ""));
        assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());

        let mut flood = String::new();
        for i in 0..400 {
            flood.push_str(&format!("error: flood {i} {pad}\n"));
        }
        let out = fold_output_with_limits(flood.as_bytes(), false, 4000, 60);
        let body = out.split_once('\n').unwrap().1;
        assert!(body.starts_with("error: flood 0 "), "{body}");
        assert!(body.contains("more diagnostic lines exceed the 4000-char budget"), "{body}");
        assert!(body.len() <= 4000 + 120, "{}", body.len());
    }

    #[test]
    fn cargo_compactor_keeps_whole_rustc_diagnostics_within_budget() {
        let mut raw = String::new();
        for i in 0..200 {
            raw.push_str(&format!("   Compiling dep_{i} v0.1.{i}\n"));
        }
        let mut error_lines = Vec::new();
        for i in 0..30 {
            let head = format!("error[E0425]: cannot find value `v{i}` in this scope");
            raw.push_str(&format!(
                "{head}\n  --> src/m{i}.rs:{i}:5\n   |\n{i:>2} |     v{i}\n   |     ^^ not found in this scope\n   |\nhelp: a local variable with a similar name exists: `w{i}`\n\n"
            ));
            error_lines.push(head);
        }
        raw.push_str("error: could not compile `demo` (lib) due to 30 previous errors\n");
        let out = compact_cargo_text(&raw, raw.len(), 101, "/tmp/aether-out/x.log");
        for head in &error_lines {
            assert!(out.lines().any(|l| l == head), "missing {head}");
        }
        assert!(out.contains("   |     ^^ not found in this scope"));
        assert!(out.contains("help: a local variable with a similar name exists: `w29`"));
        assert!(out.contains("error: could not compile `demo` (lib) due to 30 previous errors"));
        assert!(!out.contains("Compiling dep_"));
    }
}
