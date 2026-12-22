use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_TRACKED_FILES: usize = 256;
const MAX_HASHED_FILE_BYTES: u64 = 4 * 1024 * 1024;
const ALWAYS_HASH_UNDER_BYTES: u64 = 256 * 1024;
const RACY_MTIME_WINDOW_NS: u128 = 2_000_000_000;
const MAX_CMD_PATH_CANDIDATES: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalConflictKind {
    Modified,
    Deleted,
}

impl ExternalConflictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Deleted => "deleted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFileConflict {
    pub rel_path: String,
    pub kind: ExternalConflictKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified_ns: Option<u128>,
    recorded_at_ns: Option<u128>,
    blake3: [u8; 32],
}

#[derive(Debug, Default)]
pub struct WorkspaceFileWatch {
    tracked: BTreeMap<String, FileFingerprint>,
    order: VecDeque<String>,
}

fn ignored_component(name: &str) -> bool {
    matches!(
        name,
        ".git" | ".aether" | "target" | "node_modules" | ".venv" | "__pycache__"
    )
}

fn workspace_rel_key(workspace: &Path, abs_path: &Path) -> Option<String> {
    let ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let target = fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
    let rel = target.strip_prefix(&ws).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if ignored_component(&s) {
                    return None;
                }
                parts.push(s.into_owned());
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn fingerprint_file(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_HASHED_FILE_BYTES {
        return None;
    }
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    let recorded_at_ns = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos());
    let bytes = fs::read(path).ok()?;
    let hash = *blake3::hash(&bytes).as_bytes();
    Some(FileFingerprint {
        len: meta.len(),
        modified_ns,
        recorded_at_ns,
        blake3: hash,
    })
}

fn fast_meta_matches(path: &Path, prev: &FileFingerprint) -> Option<bool> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() <= ALWAYS_HASH_UNDER_BYTES {
        return Some(false);
    }
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    let (Some(m_ns), Some(prev_m_ns), Some(rec_ns)) =
        (modified_ns, prev.modified_ns, prev.recorded_at_ns)
    else {
        return Some(false);
    };
    let safe_old = rec_ns.saturating_sub(prev_m_ns) >= RACY_MTIME_WINDOW_NS;
    Some(safe_old && meta.len() == prev.len && m_ns == prev_m_ns)
}

fn clean_shell_token(raw: &str) -> &str {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']'));
    trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix(r".\"))
        .unwrap_or(trimmed)
}

impl WorkspaceFileWatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tracked_len(&self) -> usize {
        self.tracked.len()
    }

    pub fn record_file(&mut self, workspace: &Path, abs_path: &Path) -> bool {
        let Some(key) = workspace_rel_key(workspace, abs_path) else {
            return false;
        };
        let Some(fp) = fingerprint_file(abs_path) else {
            return false;
        };
        self.insert_fingerprint(key, fp);
        true
    }

    pub fn record_files_from_cmd(&mut self, workspace: &Path, cwd: &Path, cmd: &str) -> Vec<String> {
        let mut recorded = Vec::new();
        for raw_tok in cmd.split_whitespace() {
            if recorded.len() >= MAX_CMD_PATH_CANDIDATES {
                break;
            }
            let tok = clean_shell_token(raw_tok);
            if tok.is_empty()
                || tok.starts_with('-')
                || tok.contains("://")
                || tok.contains('*')
                || tok.contains('?')
                || tok.contains('$')
            {
                continue;
            }
            let candidate = Path::new(tok);
            let abs = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                cwd.join(candidate)
            };
            if abs.is_file() {
                if let Some(key) = self.record_file_key(workspace, &abs) {
                    recorded.push(key);
                }
            }
        }
        recorded
    }

    pub fn record_file_key(&mut self, workspace: &Path, abs_path: &Path) -> Option<String> {
        let key = workspace_rel_key(workspace, abs_path)?;
        let fp = fingerprint_file(abs_path)?;
        self.insert_fingerprint(key.clone(), fp);
        Some(key)
    }

    pub fn workspace_key_for(&self, workspace: &Path, abs_path: &Path) -> Option<String> {
        workspace_rel_key(workspace, abs_path)
    }

    pub fn filter_conflicts_excluding(
        conflicts: Vec<ExternalFileConflict>,
        reread_keys: &HashSet<String>,
    ) -> Vec<ExternalFileConflict> {
        if reread_keys.is_empty() {
            return conflicts;
        }
        conflicts
            .into_iter()
            .filter(|c| !reread_keys.contains(&c.rel_path))
            .collect()
    }

    pub fn check_external_conflicts(&mut self, workspace: &Path) -> Vec<ExternalFileConflict> {
        let keys: Vec<String> = self.tracked.keys().cloned().collect();
        let mut conflicts = Vec::new();
        let mut to_remove = Vec::new();
        let mut to_update: Vec<(String, FileFingerprint)> = Vec::new();

        for key in keys {
            let Some(&prev) = self.tracked.get(&key) else {
                continue;
            };
            let full = workspace_path_from_key(workspace, &key);
            match fast_meta_matches(&full, &prev) {
                Some(true) => continue,
                Some(false) => {
                    if let Some(next_fp) = fingerprint_file(&full) {
                        if next_fp.blake3 != prev.blake3 {
                            conflicts.push(ExternalFileConflict {
                                rel_path: key.clone(),
                                kind: ExternalConflictKind::Modified,
                            });
                        }
                        to_update.push((key, next_fp));
                    }
                }
                None => {
                    if !full.exists() {
                        conflicts.push(ExternalFileConflict {
                            rel_path: key.clone(),
                            kind: ExternalConflictKind::Deleted,
                        });
                        to_remove.push(key);
                    }
                }
            }
        }

        for (k, fp) in to_update {
            self.tracked.insert(k, fp);
        }
        for k in to_remove {
            self.tracked.remove(&k);
            self.order.retain(|item| item != &k);
        }
        conflicts
    }

    pub fn refresh_after_self_mutation(&mut self, workspace: &Path) {
        let keys: Vec<String> = self.tracked.keys().cloned().collect();
        let mut to_remove = Vec::new();
        let mut to_update = Vec::new();
        for key in keys {
            let full = workspace_path_from_key(workspace, &key);
            if let Some(fp) = fingerprint_file(&full) {
                to_update.push((key, fp));
            } else if !full.exists() {
                to_remove.push(key);
            }
        }
        for (k, fp) in to_update {
            self.tracked.insert(k, fp);
        }
        for k in to_remove {
            self.tracked.remove(&k);
            self.order.retain(|item| item != &k);
        }
    }

    fn insert_fingerprint(&mut self, key: String, fp: FileFingerprint) {
        if !self.tracked.contains_key(&key) {
            while self.tracked.len() >= MAX_TRACKED_FILES {
                if let Some(oldest) = self.order.pop_front() {
                    self.tracked.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(key.clone());
        }
        self.tracked.insert(key, fp);
    }
}

fn workspace_path_from_key(workspace: &Path, rel_key: &str) -> PathBuf {
    let mut p = workspace.to_path_buf();
    for seg in rel_key.split('/') {
        p.push(seg);
    }
    p
}

pub fn format_conflict_advisory(conflicts: &[ExternalFileConflict]) -> Option<String> {
    if conflicts.is_empty() {
        return None;
    }
    let summary: Vec<String> = conflicts
        .iter()
        .take(8)
        .map(|c| format!("{} ({})", c.rel_path, c.kind.as_str()))
        .collect();
    let suffix = if conflicts.len() > 8 {
        format!(" +{} more", conflicts.len() - 8)
    } else {
        String::new()
    };
    Some(format!(
        "[workspace-conflict] external change detected since last read: {}{}; re-read before editing",
        summary.join(", "),
        suffix
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn alerts_once_on_external_modification_and_silently_updates_on_self_mutation() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("src").join("lib.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "pub fn a() -> i32 { 1 }\n").unwrap();

        let mut watch = WorkspaceFileWatch::new();
        assert!(watch.record_file(dir.path(), &file));
        assert!(watch.check_external_conflicts(dir.path()).is_empty());

        fs::write(&file, "pub fn a() -> i32 { 2 }\n").unwrap();
        let conflicts = watch.check_external_conflicts(dir.path());
        assert_eq!(
            conflicts,
            vec![ExternalFileConflict {
                rel_path: "src/lib.rs".into(),
                kind: ExternalConflictKind::Modified,
            }]
        );
        let msg = format_conflict_advisory(&conflicts).unwrap();
        assert!(msg.contains("src/lib.rs (modified)"), "{msg}");
        assert!(watch.check_external_conflicts(dir.path()).is_empty());

        fs::write(&file, "pub fn a() -> i32 { 3 }\n").unwrap();
        watch.refresh_after_self_mutation(dir.path());
        assert!(watch.check_external_conflicts(dir.path()).is_empty());
    }

    #[test]
    fn alerts_on_external_deletion_and_extracts_paths_from_shell_cmd() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.rs");
        let b = dir.path().join("sub").join("b.rs");
        let git_f = dir.path().join(".git").join("HEAD");
        fs::create_dir_all(b.parent().unwrap()).unwrap();
        fs::create_dir_all(git_f.parent().unwrap()).unwrap();
        fs::write(&a, "v1").unwrap();
        fs::write(&b, "v1").unwrap();
        fs::write(&git_f, "ref: refs/heads/main\n").unwrap();

        let mut watch = WorkspaceFileWatch::new();
        let keys = watch.record_files_from_cmd(
            dir.path(),
            dir.path(),
            "cat ./a.rs && sed -n '1,10p' \"sub/b.rs\" .git/HEAD missing.rs",
        );
        assert_eq!(keys.len(), 2);
        assert_eq!(watch.tracked_len(), 2);

        fs::remove_file(&a).unwrap();
        let conflicts = watch.check_external_conflicts(dir.path());
        assert_eq!(
            conflicts,
            vec![ExternalFileConflict {
                rel_path: "a.rs".into(),
                kind: ExternalConflictKind::Deleted,
            }]
        );
        assert_eq!(watch.tracked_len(), 1);
    }
}
