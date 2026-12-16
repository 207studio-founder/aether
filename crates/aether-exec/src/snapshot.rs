use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SNAP_SEQ: AtomicU64 = AtomicU64::new(1);

const SNAPSHOT_MAX_BYTES: u64 = 512 * 1024 * 1024;
const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".aether",
    "target",
    ".bench-target",
    "node_modules",
    ".venv",
    "__pycache__",
    ".pytest_cache",
];

pub struct WorkspaceSnapshotter {
    root: PathBuf,
    snapshots: Vec<String>,
}

impl WorkspaceSnapshotter {
    pub fn new(session_id: &str) -> Self {
        let safe: String = session_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "aether-red-snap-{safe}-{}-{seq}",
            std::process::id()
        ));
        Self {
            root,
            snapshots: Vec::new(),
        }
    }

    pub fn capture(&mut self, workspace: &Path, label: &str) -> Result<bool, String> {
        let mut total_bytes = 0u64;
        if !measure_tree(workspace, &mut total_bytes, SNAPSHOT_MAX_BYTES)
            .map_err(|e| e.to_string())?
        {
            return Ok(false);
        }
        let dest = self.root.join(label);
        if dest.exists() {
            let _ = fs::remove_dir_all(&dest);
        }
        copy_tree(workspace, &dest).map_err(|e| e.to_string())?;
        if !self.snapshots.iter().any(|s| s == label) {
            self.snapshots.push(label.to_string());
        }
        Ok(true)
    }

    pub fn restore(&self, workspace: &Path, label: &str) -> Result<(), String> {
        let src = self.root.join(label);
        if !src.is_dir() {
            return Err(format!("missing snapshot: {label}"));
        }
        sync_restore(&src, workspace).map_err(|e| e.to_string())
    }
}

impl Drop for WorkspaceSnapshotter {
    fn drop(&mut self) {
        if self.root.exists() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn is_excluded(name: &str) -> bool {
    EXCLUDED_DIRS.contains(&name)
}

fn measure_tree(dir: &Path, total: &mut u64, limit: u64) -> std::io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_excluded(&name.to_string_lossy()) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if !measure_tree(&entry.path(), total, limit)? {
                return Ok(false);
            }
        } else {
            *total = total.saturating_add(meta.len());
            if *total > limit {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_excluded(&name.to_string_lossy()) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            copy_symlink(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            copy_tree(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
            let _ = fs::set_permissions(&dst_path, meta.permissions());
        }
    }
    Ok(())
}

fn sync_restore(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    let mut keep_names = HashSet::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_excluded(&name_str) {
            continue;
        }
        keep_names.insert(name.clone());
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            if dst_path.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&dst_path);
                let _ = fs::remove_dir_all(&dst_path);
            }
            copy_symlink(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            if dst_path.symlink_metadata().is_ok() && !dst_path.is_dir() {
                fs::remove_file(&dst_path)?;
            }
            sync_restore(&src_path, &dst_path)?;
        } else {
            if dst_path.is_dir() {
                fs::remove_dir_all(&dst_path)?;
            }
            fs::copy(&src_path, &dst_path)?;
            let _ = fs::set_permissions(&dst_path, meta.permissions());
        }
    }
    for entry in fs::read_dir(dst)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_excluded(&name.to_string_lossy()) || keep_names.contains(&name) {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    let target = fs::read_link(src)?;
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(not(unix))]
fn copy_symlink(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Ok(())
}
