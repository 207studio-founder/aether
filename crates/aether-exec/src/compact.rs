use aether_core::{BlobStore, SpillOutcome, DEFAULT_SPILL_THRESHOLD};
use std::collections::BTreeMap;

const GENERAL_SHELL_SPILL_BYTES: usize = 16_384;
const GENERAL_SHELL_SPILL_LINES: usize = 320;
const MAX_INLINE_LINE_BYTES: usize = 2_048;

pub fn compact_shell_output(
    cmd: &str,
    raw: &[u8],
    exit_code: i32,
    blobs: &BlobStore,
) -> String {
    let text = String::from_utf8_lossy(raw);
    if raw.len() <= DEFAULT_SPILL_THRESHOLD {
        return text.into_owned();
    }

    let handle = blobs
        .put(raw)
        .map(|h| format!("blob://{}", &h[..12.min(h.len())]))
        .unwrap_or_else(|_| "blob://error".to_string());

    let trimmed = cmd.trim();
    if trimmed.contains("cargo test") || trimmed.contains("cargo check") || trimmed.contains("cargo build") {
        return compact_cargo_text(&text, raw.len(), exit_code, &handle);
    }
    if trimmed.contains("git diff") {
        return compact_git_diff_text(&text, raw.len(), &handle);
    }
    if trimmed.starts_with("rg ") || trimmed.contains(" rg ") {
        return compact_rg_text(&text, raw.len(), &handle);
    }

    let line_count = text.lines().count();
    let max_line = text.lines().map(str::len).max().unwrap_or(0);
    if raw.len() <= GENERAL_SHELL_SPILL_BYTES
        && line_count <= GENERAL_SHELL_SPILL_LINES
        && max_line <= MAX_INLINE_LINE_BYTES
    {
        return text.into_owned();
    }

    match blobs.spill_if_large(raw, DEFAULT_SPILL_THRESHOLD) {
        Ok(SpillOutcome::Spilled { preview, .. }) => preview,
        Ok(SpillOutcome::Inline(s)) => s,
        Err(_) => text.into_owned(),
    }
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
