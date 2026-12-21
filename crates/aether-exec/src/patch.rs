use aether_core::{BlobError, BlobStore};
use aether_policy::{PolicyError, PolicyGate};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

const READ_SPILL_BYTES: usize = 12_288;
const READ_SPILL_LINES: usize = 300;
const READ_RANGE_SPILL_BYTES: usize = 24_576;
const READ_RANGE_SPILL_LINES: usize = 450;
const READ_MAX_LINE_BYTES: usize = 2_048;

#[derive(Debug, Error)]
pub enum PatchError {
    #[error("policy error: {0}")]
    Policy(#[from] PolicyError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("blob error: {0}")]
    Blob(#[from] BlobError),
    #[error("invalid line range {start}..={end} for file with {total} lines")]
    InvalidRange { start: usize, end: usize, total: usize },
    #[error("line {line} hash mismatch: expected {expected}, actual {actual}")]
    HashMismatch {
        line: usize,
        expected: String,
        actual: String,
    },
    #[error("target substring not found in {0}")]
    TargetNotFound(String),
    #[error("target substring matched {count} times in {path}; must be unique")]
    AmbiguousTarget { count: usize, path: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PatchOp {
    Read {
        path: String,
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    Write {
        path: String,
        content: String,
    },
    Replace {
        path: String,
        old: String,
        new: String,
    },
    HashReplace {
        path: String,
        start_line: usize,
        start_hash: String,
        end_line: usize,
        end_hash: String,
        content: String,
    },
}

#[derive(Debug, Clone)]
pub struct PatchOutcome {
    pub output: String,
    pub changed_file: Option<(String, String)>,
}

pub fn line_hash2(line: &str) -> String {
    let digest = blake3::hash(line.as_bytes());
    let hex_str = hex::encode(digest.as_bytes());
    hex_str[..2].to_string()
}

pub fn read_hashlines(
    path: &Path,
    display_path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    blobs: &BlobStore,
) -> Result<String, PatchError> {
    let raw = fs::read(path)?;
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    let is_bounded = start_line.is_some() || end_line.is_some();
    let s = start_line.unwrap_or(1).max(1);
    let e = end_line.unwrap_or(total).min(total);

    if total == 0 {
        return Ok(format!("[{display_path}: empty file (0 lines)]"));
    }
    if s > e || s > total {
        return Err(PatchError::InvalidRange {
            start: s,
            end: e,
            total,
        });
    }

    let slice = &lines[(s - 1)..e];
    let slice_bytes: usize = slice.iter().map(|l| l.len() + 1).sum();
    let max_line = lines.iter().map(|l| l.len()).max().unwrap_or(0);

    if !is_bounded && (raw.len() > READ_SPILL_BYTES || total > READ_SPILL_LINES || max_line > READ_MAX_LINE_BYTES) {
        let hash = blobs.put(&raw)?;
        let handle = format!("blob://{}", &hash[..12.min(hash.len())]);
        return Ok(format_read_outline(display_path, &lines, raw.len(), &handle));
    }

    if is_bounded && (slice_bytes > READ_RANGE_SPILL_BYTES || slice.len() > READ_RANGE_SPILL_LINES || max_line > READ_MAX_LINE_BYTES) {
        let hash = blobs.put(&raw)?;
        let handle = format!("blob://{}", &hash[..12.min(hash.len())]);
        let mut out = format!(
            "[{display_path} range {s}..={e} ({slice_bytes}B) spilled -> {handle}; showing head/tail]\n"
        );
        let head_end = (s - 1 + 20).min(e);
        for (idx, line) in lines.iter().enumerate().take(head_end).skip(s - 1) {
            out.push_str(&format!(
                "{}:{}|{}\n",
                idx + 1,
                line_hash2(line),
                truncate_chars(line, 240)
            ));
        }
        if head_end < e {
            let tail_from = e.saturating_sub(15).max(head_end);
            if tail_from > head_end {
                out.push_str("...\n");
            }
            for (idx, line) in lines.iter().enumerate().take(e).skip(tail_from) {
                out.push_str(&format!(
                    "{}:{}|{}\n",
                    idx + 1,
                    line_hash2(line),
                    truncate_chars(line, 240)
                ));
            }
        }
        return Ok(out);
    }

    let mut out = format!("[{display_path} lines {s}..={e} of {total}]\n");
    for (idx, line) in lines.iter().enumerate().take(e).skip(s - 1) {
        out.push_str(&format!(
            "{}:{}|{}\n",
            idx + 1,
            line_hash2(line),
            truncate_chars(line, 512)
        ));
    }
    Ok(out)
}

fn format_read_outline(display_path: &str, lines: &[&str], total_bytes: usize, handle: &str) -> String {
    let mut out = format!(
        "[{display_path} compacted: {total_bytes}B / {} lines -> {handle}]\n",
        lines.len()
    );
    out.push_str("Outline (use patch(op='read', start_line, end_line) or ctx(op='inspect_blob')):\n");
    let mut symbols = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let is_sym = t.starts_with("pub fn ")
            || t.starts_with("fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("async fn ")
            || t.starts_with("pub struct ")
            || t.starts_with("struct ")
            || t.starts_with("pub enum ")
            || t.starts_with("enum ")
            || t.starts_with("impl ")
            || t.starts_with("pub trait ")
            || t.starts_with("trait ")
            || t.starts_with("def ")
            || t.starts_with("class ")
            || t.starts_with("export ");
        if is_sym {
            out.push_str(&format!(
                "  {}:{}|{}\n",
                idx + 1,
                line_hash2(line),
                truncate_chars(t, 200)
            ));
            symbols += 1;
            if symbols >= 45 {
                break;
            }
        }
    }
    if symbols == 0 {
        let head_end = lines.len().min(20);
        for (idx, line) in lines[..head_end].iter().enumerate() {
            out.push_str(&format!(
                "{}:{}|{}\n",
                idx + 1,
                line_hash2(line),
                truncate_chars(line, 240)
            ));
        }
        if head_end < lines.len() {
            let tail_start = lines.len().saturating_sub(10).max(head_end);
            if tail_start > head_end {
                out.push_str("...\n");
            }
            for (off, line) in lines[tail_start..].iter().enumerate() {
                out.push_str(&format!(
                    "{}:{}|{}\n",
                    tail_start + off + 1,
                    line_hash2(line),
                    truncate_chars(line, 240)
                ));
            }
        }
    }
    out
}

pub fn apply_patch(
    gate: &PolicyGate,
    op: &PatchOp,
    blobs: &BlobStore,
) -> Result<PatchOutcome, PatchError> {
    match op {
        PatchOp::Read {
            path,
            start_line,
            end_line,
        } => {
            let resolved = gate.resolve_path(path, false)?;
            let out = read_hashlines(&resolved, path, *start_line, *end_line, blobs)?;
            Ok(PatchOutcome {
                output: out,
                changed_file: None,
            })
        }
        PatchOp::Write { path, content } => {
            let resolved = gate.resolve_path(path, true)?;
            atomic_write_text(&resolved, content)?;
            let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
            Ok(PatchOutcome {
                output: format!("wrote {} ({} bytes, blake3:{})", path, content.len(), &hash[..12]),
                changed_file: Some((path.clone(), hash)),
            })
        }
        PatchOp::Replace { path, old, new } => {
            let resolved = gate.resolve_path(path, true)?;
            let existing = fs::read_to_string(&resolved)?;
            let count = existing.matches(old.as_str()).count();
            if count == 0 {
                return Err(PatchError::TargetNotFound(path.clone()));
            }
            if count > 1 {
                return Err(PatchError::AmbiguousTarget {
                    count,
                    path: path.clone(),
                });
            }
            let updated = existing.replacen(old.as_str(), new.as_str(), 1);
            atomic_write_text(&resolved, &updated)?;
            let hash = blake3::hash(updated.as_bytes()).to_hex().to_string();
            Ok(PatchOutcome {
                output: format!("patched {} (replace, blake3:{})", path, &hash[..12]),
                changed_file: Some((path.clone(), hash)),
            })
        }
        PatchOp::HashReplace {
            path,
            start_line,
            start_hash,
            end_line,
            end_hash,
            content,
        } => {
            let resolved = gate.resolve_path(path, true)?;
            let existing = fs::read_to_string(&resolved)?;
            let line_ending = if existing.contains("\r\n") { "\r\n" } else { "\n" };
            let had_trailing_nl = existing.ends_with('\n');
            let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();
            let total = lines.len();
            if *start_line == 0 || *start_line > *end_line || *end_line > total {
                return Err(PatchError::InvalidRange {
                    start: *start_line,
                    end: *end_line,
                    total,
                });
            }
            let actual_start = line_hash2(&lines[*start_line - 1]);
            if actual_start != *start_hash {
                return Err(PatchError::HashMismatch {
                    line: *start_line,
                    expected: start_hash.clone(),
                    actual: actual_start,
                });
            }
            let actual_end = line_hash2(&lines[*end_line - 1]);
            if actual_end != *end_hash {
                return Err(PatchError::HashMismatch {
                    line: *end_line,
                    expected: end_hash.clone(),
                    actual: actual_end,
                });
            }

            let replacement_lines: Vec<String> = if content.is_empty() {
                Vec::new()
            } else {
                content.lines().map(ToString::to_string).collect()
            };
            lines.splice((*start_line - 1)..*end_line, replacement_lines);
            let mut updated = lines.join(line_ending);
            if had_trailing_nl && !updated.is_empty() {
                updated.push_str(line_ending);
            }
            atomic_write_text(&resolved, &updated)?;
            let hash = blake3::hash(updated.as_bytes()).to_hex().to_string();
            Ok(PatchOutcome {
                output: format!(
                    "patched {} lines {}..={} (blake3:{})",
                    path,
                    start_line,
                    end_line,
                    &hash[..12]
                ),
                changed_file: Some((path.clone(), hash)),
            })
        }
    }
}

pub(crate) fn atomic_write_text(path: &Path, content: &str) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-patch-{}", Uuid::new_v4()));
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = opts.open(&tmp)?;
        if let Some(perms) = &existing_perms {
            let _ = f.set_permissions(perms.clone());
        }
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn truncate_chars(line: &str, max_chars: usize) -> String {
    let mut end = line.len();
    for (count, (idx, _)) in line.char_indices().enumerate() {
        if count == max_chars {
            end = idx;
            break;
        }
    }
    if end < line.len() {
        format!("{}...", &line[..end])
    } else {
        line.to_string()
    }
}
