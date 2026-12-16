use aether_core::{BlobStore, DEFAULT_SPILL_THRESHOLD};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use uuid::Uuid;

const FOLD_OUTPUT_CHAR_LIMIT: usize = 12_000;
const FOLD_OUTPUT_LINE_LIMIT: usize = 240;
const FOLD_RUN_MIN: usize = 4;
const HEAD_KEEP_LINES: usize = 80;
const TAIL_KEEP_LINES: usize = 60;

pub fn compact_shell_output(
    cmd: &str,
    raw: &[u8],
    exit_code: i32,
    blobs: &BlobStore,
) -> String {
    let text = String::from_utf8_lossy(raw);
    let trimmed = cmd.trim();
    if raw.len() > DEFAULT_SPILL_THRESHOLD {
        let handle = blobs
            .put(raw)
            .map(|h| format!("blob://{}", &h[..12.min(h.len())]))
            .unwrap_or_else(|_| "blob://error".to_string());
        if trimmed.contains("cargo test")
            || trimmed.contains("cargo check")
            || trimmed.contains("cargo build")
        {
            return compact_cargo_text(&text, raw.len(), exit_code, &handle);
        }
        if trimmed.contains("git diff") {
            return compact_git_diff_text(&text, raw.len(), &handle);
        }
        if trimmed.starts_with("rg ") || trimmed.contains(" rg ") {
            return compact_rg_text(&text, raw.len(), &handle);
        }
    }

    fold_output_lossless(raw, blobs)
}

pub fn fold_output_lossless(raw: &[u8], blobs: &BlobStore) -> String {
    let raw_text = String::from_utf8_lossy(raw);
    let cleaned = normalize_terminal_frames(&raw_text);
    let lines: Vec<&str> = cleaned.lines().collect();
    if lines.is_empty() {
        return String::new();
    }

    let folded_lines = fold_repetitive_runs(&lines);
    let folded_text = folded_lines.join("\n");

    if folded_text.len() <= FOLD_OUTPUT_CHAR_LIMIT && folded_lines.len() <= FOLD_OUTPUT_LINE_LIMIT {
        return folded_text;
    }

    let _ = blobs.put(raw);
    let overflow_path = write_overflow_log(raw);
    let anchor_indices = collect_anchor_window(&folded_lines);

    let mut out_lines: Vec<String> = Vec::new();
    let total_folded = folded_lines.len();
    let head_end = HEAD_KEEP_LINES.min(total_folded);
    let tail_start = total_folded.saturating_sub(TAIL_KEEP_LINES).max(head_end);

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
    if preview.len() > FOLD_OUTPUT_CHAR_LIMIT {
        preview = truncate_chars_safe(&preview, FOLD_OUTPUT_CHAR_LIMIT);
    }
    let path_note = overflow_path
        .map(|p| p.display().to_string())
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
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if nc.is_ascii_alphabetic() || nc == '@' || nc == '`' {
                        break;
                    }
                }
                continue;
            }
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
            while j < lines.len()
                && !is_diagnostic_anchor(lines[j])
                && templates[j] == *tpl
            {
                j += 1;
            }
        }
        let run_len = j - i;
        if run_len >= FOLD_RUN_MIN {
            out.push(lines[i].to_string());
            out.push(format!("  [... ×{} similar lines folded ...]", run_len - 2));
            out.push(lines[j - 1].to_string());
        } else {
            for k in i..j {
                out.push(lines[k].to_string());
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
        for tail in lines.iter().rev().take(12).collect::<Vec<_>>().into_iter().rev() {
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
