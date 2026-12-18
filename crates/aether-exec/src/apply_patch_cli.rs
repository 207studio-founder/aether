use crate::patch::atomic_write_text;
use crate::policy::{PolicyGate, SandboxPolicy};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
enum FilePatchOp {
    Add {
        path: String,
        lines: Vec<String>,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<PatchHunk>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PatchHunk {
    hint_old_start: Option<usize>,
    lines: Vec<HunkLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

pub fn run_apply_patch_stdin(
    workspace: &Path,
    policy: SandboxPolicy,
    input: &str,
) -> Result<String, String> {
    let ops = parse_patch_input(input)?;
    if ops.is_empty() {
        return Err("empty patch: no file operations found".into());
    }
    let gate = PolicyGate::new(workspace, policy);
    let mut summary = Vec::with_capacity(ops.len());

    for op in ops {
        match op {
            FilePatchOp::Add { path, lines } => {
                let resolved = gate.resolve_path(&path, true).map_err(|e| e.to_string())?;
                let content = join_lines(&lines, true);
                atomic_write_text(&resolved, &content).map_err(|e| e.to_string())?;
                summary.push(format!("A {path}"));
            }
            FilePatchOp::Delete { path } => {
                let resolved = gate.resolve_path(&path, true).map_err(|e| e.to_string())?;
                if !resolved.exists() {
                    return Err(format!("cannot delete missing file: {path}"));
                }
                fs::remove_file(&resolved).map_err(|e| e.to_string())?;
                summary.push(format!("D {path}"));
            }
            FilePatchOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let resolved = gate.resolve_path(&path, true).map_err(|e| e.to_string())?;
                let existing = fs::read_to_string(&resolved)
                    .map_err(|e| format!("failed to read {path}: {e}"))?;
                let trailing_nl = existing.ends_with('\n') || existing.is_empty();
                let mut file_lines: Vec<String> =
                    existing.lines().map(ToString::to_string).collect();

                for (idx, hunk) in hunks.iter().enumerate() {
                    apply_hunk(&mut file_lines, hunk, &path, idx + 1)?;
                }

                let updated = join_lines(&file_lines, trailing_nl);
                if let Some(dest) = move_to {
                    let dest_resolved = gate.resolve_path(&dest, true).map_err(|e| e.to_string())?;
                    atomic_write_text(&dest_resolved, &updated).map_err(|e| e.to_string())?;
                    if dest_resolved != resolved {
                        let _ = fs::remove_file(&resolved);
                    }
                    summary.push(format!("M {path} -> {dest}"));
                } else {
                    atomic_write_text(&resolved, &updated).map_err(|e| e.to_string())?;
                    summary.push(format!("M {path}"));
                }
            }
        }
    }

    Ok(format!("Success. Updated the following files:\n{}", summary.join("\n")))
}

fn join_lines(lines: &[String], trailing_nl: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    out
}

fn parse_patch_input(input: &str) -> Result<Vec<FilePatchOp>, String> {
    let lines: Vec<&str> = input.lines().collect();
    if lines.iter().any(|l| l.trim() == "*** Begin Patch") {
        parse_codex_patch(&lines)
    } else {
        parse_unified_diff(&lines)
    }
}

fn parse_codex_patch(lines: &[&str]) -> Result<Vec<FilePatchOp>, String> {
    let mut idx = lines
        .iter()
        .position(|l| l.trim() == "*** Begin Patch")
        .ok_or_else(|| "missing *** Begin Patch".to_string())?
        + 1;
    let mut ops = Vec::new();

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed == "*** End Patch" {
            return Ok(ops);
        }
        if let Some(path) = line.strip_prefix("*** Add File:") {
            let path = path.trim().to_string();
            idx += 1;
            let mut content_lines = Vec::new();
            while idx < lines.len() {
                let cur = lines[idx];
                if cur.starts_with("*** ") {
                    break;
                }
                if let Some(rest) = cur.strip_prefix('+') {
                    content_lines.push(rest.to_string());
                } else if cur.is_empty() {
                    content_lines.push(String::new());
                } else {
                    return Err(format!("invalid Add File line in {path}: {cur}"));
                }
                idx += 1;
            }
            ops.push(FilePatchOp::Add {
                path,
                lines: content_lines,
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File:") {
            ops.push(FilePatchOp::Delete {
                path: path.trim().to_string(),
            });
            idx += 1;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Update File:") {
            let path = path.trim().to_string();
            idx += 1;
            let mut move_to = None;
            if idx < lines.len() {
                if let Some(dest) = lines[idx].strip_prefix("*** Move to:") {
                    move_to = Some(dest.trim().to_string());
                    idx += 1;
                }
            }
            let mut hunks = Vec::new();
            let mut current: Option<PatchHunk> = None;
            while idx < lines.len() {
                let cur = lines[idx];
                if cur.trim() == "*** End Patch"
                    || cur.starts_with("*** Add File:")
                    || cur.starts_with("*** Delete File:")
                    || cur.starts_with("*** Update File:")
                {
                    break;
                }
                if cur.trim() == "*** End of File" {
                    idx += 1;
                    continue;
                }
                if cur.starts_with("@@") {
                    if let Some(h) = current.take() {
                        if !h.lines.is_empty() {
                            hunks.push(h);
                        }
                    }
                    current = Some(PatchHunk {
                        hint_old_start: parse_unified_hunk_start(cur),
                        lines: Vec::new(),
                    });
                    idx += 1;
                    continue;
                }
                let h = current.get_or_insert_with(|| PatchHunk {
                    hint_old_start: None,
                    lines: Vec::new(),
                });
                if let Some(rest) = cur.strip_prefix(' ') {
                    h.lines.push(HunkLine::Context(rest.to_string()));
                } else if let Some(rest) = cur.strip_prefix('-') {
                    h.lines.push(HunkLine::Remove(rest.to_string()));
                } else if let Some(rest) = cur.strip_prefix('+') {
                    h.lines.push(HunkLine::Add(rest.to_string()));
                } else if cur.is_empty() {
                    h.lines.push(HunkLine::Context(String::new()));
                } else {
                    return Err(format!("invalid hunk line in {path}: {cur}"));
                }
                idx += 1;
            }
            if let Some(h) = current.take() {
                if !h.lines.is_empty() {
                    hunks.push(h);
                }
            }
            ops.push(FilePatchOp::Update {
                path,
                move_to,
                hunks,
            });
            continue;
        }
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }
        return Err(format!("unexpected patch directive: {line}"));
    }

    Err("missing *** End Patch".into())
}

fn parse_unified_diff(lines: &[&str]) -> Result<Vec<FilePatchOp>, String> {
    let mut ops = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];
        if let Some(old_raw) = line.strip_prefix("--- ") {
            let old_path = normalize_diff_path(old_raw);
            idx += 1;
            let Some(new_raw) = lines.get(idx).and_then(|l| l.strip_prefix("+++ ")) else {
                return Err("unified diff missing +++ header".into());
            };
            let new_path = normalize_diff_path(new_raw);
            idx += 1;

            let mut hunks = Vec::new();
            while idx < lines.len() && !lines[idx].starts_with("--- ") && !lines[idx].starts_with("diff --git ") {
                let cur = lines[idx];
                if cur.starts_with("@@") {
                    let hint = parse_unified_hunk_start(cur);
                    idx += 1;
                    let mut hlines = Vec::new();
                    while idx < lines.len() {
                        let hl = lines[idx];
                        if hl.starts_with("@@") || hl.starts_with("--- ") || hl.starts_with("diff --git ") {
                            break;
                        }
                        if hl == "\\ No newline at end of file" {
                            idx += 1;
                            continue;
                        }
                        if let Some(rest) = hl.strip_prefix(' ') {
                            hlines.push(HunkLine::Context(rest.to_string()));
                        } else if let Some(rest) = hl.strip_prefix('-') {
                            hlines.push(HunkLine::Remove(rest.to_string()));
                        } else if let Some(rest) = hl.strip_prefix('+') {
                            hlines.push(HunkLine::Add(rest.to_string()));
                        } else if hl.is_empty() {
                            hlines.push(HunkLine::Context(String::new()));
                        } else {
                            break;
                        }
                        idx += 1;
                    }
                    hunks.push(PatchHunk {
                        hint_old_start: hint,
                        lines: hlines,
                    });
                } else {
                    idx += 1;
                }
            }

            if old_path == "/dev/null" {
                let added: Vec<String> = hunks
                    .into_iter()
                    .flat_map(|h| h.lines)
                    .filter_map(|l| match l {
                        HunkLine::Add(s) => Some(s),
                        _ => None,
                    })
                    .collect();
                ops.push(FilePatchOp::Add {
                    path: new_path,
                    lines: added,
                });
            } else if new_path == "/dev/null" {
                ops.push(FilePatchOp::Delete { path: old_path });
            } else {
                let move_to = (old_path != new_path).then(|| new_path.clone());
                ops.push(FilePatchOp::Update {
                    path: old_path,
                    move_to,
                    hunks,
                });
            }
            continue;
        }
        idx += 1;
    }

    Ok(ops)
}

fn normalize_diff_path(raw: &str) -> String {
    let token = raw.split('\t').next().unwrap_or(raw).trim();
    if token == "/dev/null" {
        return "/dev/null".to_string();
    }
    token
        .strip_prefix("a/")
        .or_else(|| token.strip_prefix("b/"))
        .unwrap_or(token)
        .to_string()
}

fn parse_unified_hunk_start(header: &str) -> Option<usize> {
    let minus_pos = header.find('-')?;
    let after = &header[(minus_pos + 1)..];
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok().map(|n| n.saturating_sub(1))
}

fn apply_hunk(
    file_lines: &mut Vec<String>,
    hunk: &PatchHunk,
    path: &str,
    hunk_num: usize,
) -> Result<(), String> {
    let old_seq: Vec<&str> = hunk
        .lines
        .iter()
        .filter_map(|l| match l {
            HunkLine::Context(s) | HunkLine::Remove(s) => Some(s.as_str()),
            HunkLine::Add(_) => None,
        })
        .collect();
    let new_seq: Vec<String> = hunk
        .lines
        .iter()
        .filter_map(|l| match l {
            HunkLine::Context(s) | HunkLine::Add(s) => Some(s.clone()),
            HunkLine::Remove(_) => None,
        })
        .collect();

    if old_seq.is_empty() {
        let insert_at = hunk
            .hint_old_start
            .map(|i| i.min(file_lines.len()))
            .unwrap_or(file_lines.len());
        file_lines.splice(insert_at..insert_at, new_seq);
        return Ok(());
    }

    let pos = find_match_position(file_lines, &old_seq, hunk.hint_old_start).ok_or_else(|| {
        format!("failed to find hunk #{hunk_num} context in {path}")
    })?;
    file_lines.splice(pos..(pos + old_seq.len()), new_seq);
    Ok(())
}

fn find_match_position(
    haystack: &[String],
    needle: &[&str],
    hint: Option<usize>,
) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let max_start = haystack.len() - needle.len();

    let mut order: Vec<usize> = (0..=max_start).collect();
    if let Some(h) = hint {
        order.sort_by_key(|&i| i.abs_diff(h));
    }

    for &start in &order {
        if (0..needle.len()).all(|j| haystack[start + j] == needle[j]) {
            return Some(start);
        }
    }
    for &start in &order {
        if (0..needle.len()).all(|j| haystack[start + j].trim_end() == needle[j].trim_end()) {
            return Some(start);
        }
    }
    let trimmed_matches: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&start| (0..needle.len()).all(|j| haystack[start + j].trim() == needle[j].trim()))
        .collect();
    if trimmed_matches.len() == 1 {
        return Some(trimmed_matches[0]);
    }
    let collapsed_matches: Vec<usize> = order
        .iter()
        .copied()
        .filter(|&start| {
            (0..needle.len()).all(|j| {
                haystack[start + j]
                    .split_whitespace()
                    .eq(needle[j].split_whitespace())
            })
        })
        .collect();
    if collapsed_matches.len() == 1 {
        return Some(collapsed_matches[0]);
    }
    None
}
