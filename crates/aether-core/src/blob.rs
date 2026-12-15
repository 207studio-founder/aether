use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_SPILL_THRESHOLD: usize = 3072;
const MAX_READ_SLICE_LINES: usize = 400;
const MAX_INLINE_PREVIEW_BYTES: usize = 2048;

#[derive(Debug, Error)]
pub enum BlobError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("blob not found for prefix: {0}")]
    NotFound(String),
    #[error("ambiguous blob prefix: {0}")]
    Ambiguous(String),
    #[error("invalid blob handle: {0}")]
    InvalidHandle(String),
    #[error("blob integrity mismatch for {0}")]
    IntegrityMismatch(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpillOutcome {
    Inline(String),
    Spilled {
        hash: String,
        handle: String,
        bytes: usize,
        lines: usize,
        preview: String,
    },
}

impl SpillOutcome {
    pub fn as_text(&self) -> &str {
        match self {
            SpillOutcome::Inline(s) => s,
            SpillOutcome::Spilled { preview, .. } => preview,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn put(&self, data: &[u8]) -> Result<String, BlobError> {
        let hash = blake3::hash(data).to_hex().to_string();
        let target = self.root.join(format!("{hash}.blob"));
        if target.exists() {
            if let Ok(existing_hash) = hash_file(&target) {
                if existing_hash == hash {
                    return Ok(hash);
                }
            }
        }
        let tmp = self.root.join(format!(".tmp-{}-{}.blob", hash, Uuid::new_v4()));
        {
            let mut file = File::create(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(hash)
    }

    pub fn spill_if_large(
        &self,
        data: &[u8],
        threshold: usize,
    ) -> Result<SpillOutcome, BlobError> {
        let text = String::from_utf8_lossy(data).into_owned();
        if data.len() <= threshold {
            return Ok(SpillOutcome::Inline(text));
        }

        let hash = self.put(data)?;
        let short = &hash[..12.min(hash.len())];
        let handle = format!("blob://{short}");
        let all_lines: Vec<&str> = text.lines().collect();
        let total_lines = all_lines.len();
        let total_bytes = data.len();

        let mut preview = String::new();
        preview.push_str(&format!(
            "[spilled {total_bytes}B / {total_lines} lines -> {handle}]\n"
        ));
        if total_lines <= 35 {
            for (idx, line) in all_lines.iter().enumerate() {
                if preview.len() >= MAX_INLINE_PREVIEW_BYTES {
                    preview.push_str(&format!(
                        "... (truncated single/short-line payload; use ctx(op='inspect_blob', blob='{handle}', start_line={}, max_lines=50))\n",
                        idx + 1
                    ));
                    break;
                }
                preview.push_str(&format!("{}: {}\n", idx + 1, truncate_line(line, 240)));
            }
        } else {
            for (idx, line) in all_lines.iter().take(20).enumerate() {
                preview.push_str(&format!("{}: {}\n", idx + 1, truncate_line(line, 240)));
            }
            let omitted = total_lines.saturating_sub(35);
            preview.push_str(&format!(
                "... ({omitted} lines omitted; use ctx(op='inspect_blob', blob='{handle}', start_line=21, max_lines=100)) ...\n"
            ));
            let tail_start = total_lines.saturating_sub(15);
            for (offset, line) in all_lines[tail_start..].iter().enumerate() {
                preview.push_str(&format!(
                    "{}: {}\n",
                    tail_start + offset + 1,
                    truncate_line(line, 240)
                ));
            }
        }

        Ok(SpillOutcome::Spilled {
            hash,
            handle,
            bytes: total_bytes,
            lines: total_lines,
            preview,
        })
    }

    pub fn resolve_path(&self, handle_or_prefix: &str) -> Result<PathBuf, BlobError> {
        let trimmed = handle_or_prefix.trim();
        let prefix = trimmed.strip_prefix("blob://").unwrap_or(trimmed);
        if prefix.len() < 6 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(BlobError::InvalidHandle(handle_or_prefix.to_string()));
        }

        let exact = self.root.join(format!("{prefix}.blob"));
        if exact.exists() {
            verify_blob_integrity(&exact)?;
            return Ok(exact);
        }

        let mut matches = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if let Some(stem) = s.strip_suffix(".blob") {
                if !s.starts_with('.') && stem.starts_with(prefix) {
                    matches.push(entry.path());
                }
            }
        }

        match matches.len() {
            0 => Err(BlobError::NotFound(prefix.to_string())),
            1 => {
                let p = matches.remove(0);
                verify_blob_integrity(&p)?;
                Ok(p)
            }
            _ => Err(BlobError::Ambiguous(prefix.to_string())),
        }
    }

    pub fn read_slice(
        &self,
        handle_or_prefix: &str,
        start_line: usize,
        max_lines: usize,
    ) -> Result<String, BlobError> {
        let path = self.resolve_path(handle_or_prefix)?;
        let start = start_line.max(1);
        let limit = max_lines.clamp(1, MAX_READ_SLICE_LINES);
        let end_target = start.saturating_add(limit).saturating_sub(1);

        let file = File::open(&path)?;
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        let mut line_no = 0usize;
        let mut collected = Vec::new();

        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            line_no += 1;
            if line_no >= start && line_no <= end_target {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let text = String::from_utf8_lossy(&buf);
                collected.push(format!("{line_no}: {}", truncate_line(&text, 512)));
            }
        }

        let shown_end = if collected.is_empty() {
            start.saturating_sub(1)
        } else {
            start + collected.len() - 1
        };
        let mut out = format!(
            "[blob {} lines {}-{} of {}]\n",
            handle_or_prefix,
            if line_no == 0 || collected.is_empty() { 0 } else { start },
            shown_end,
            line_no
        );
        for line in collected {
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

fn verify_blob_integrity(path: &Path) -> Result<(), BlobError> {
    let expected = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let actual = hash_file(path)?;
    if actual != expected {
        return Err(BlobError::IntegrityMismatch(expected));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String, BlobError> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    let mut byte_end = line.len();
    for (count, (idx, _)) in line.char_indices().enumerate() {
        if count == max_chars {
            byte_end = idx;
            break;
        }
    }
    if byte_end < line.len() {
        format!("{}...", &line[..byte_end])
    } else {
        line.to_string()
    }
}
