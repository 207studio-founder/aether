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
        copy_tree(workspace, &dest, cfg!(windows)).map_err(|e| e.to_string())?;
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
        sync_restore(&src, workspace, cfg!(windows)).map_err(|e| e.to_string())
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

#[cfg(windows)]
fn is_reparse_dir(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let attrs = meta.file_attributes();
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 && attrs & FILE_ATTRIBUTE_DIRECTORY != 0
}

#[cfg(not(windows))]
fn is_reparse_dir(_meta: &fs::Metadata) -> bool {
    false
}

fn is_link_like(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || is_reparse_dir(meta)
}

fn measure_tree(dir: &Path, total: &mut u64, limit: u64) -> std::io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_excluded(&name.to_string_lossy()) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if is_link_like(&meta) {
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

fn copy_tree(src: &Path, dst: &Path, skip_links: bool) -> std::io::Result<()> {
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
        if is_link_like(&meta) {
            if !skip_links {
                copy_symlink(&src_path, &dst_path)?;
            }
        } else if meta.is_dir() {
            copy_tree(&src_path, &dst_path, skip_links)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
            let _ = fs::set_permissions(&dst_path, meta.permissions());
        }
    }
    Ok(())
}

fn unlink_link(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path).or_else(|_| fs::remove_dir(path))
}

fn sync_restore(src: &Path, dst: &Path, preserve_links: bool) -> std::io::Result<()> {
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
        if preserve_links && dst_path.symlink_metadata().is_ok_and(|m| is_link_like(&m)) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        if is_link_like(&meta) {
            if preserve_links {
                continue;
            }
            if dst_path.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&dst_path);
                let _ = fs::remove_dir_all(&dst_path);
            }
            copy_symlink(&src_path, &dst_path)?;
        } else if meta.is_dir() {
            if let Ok(existing) = dst_path.symlink_metadata() {
                if is_link_like(&existing) {
                    unlink_link(&dst_path)?;
                } else if !existing.is_dir() {
                    fs::remove_file(&dst_path)?;
                }
            }
            sync_restore(&src_path, &dst_path, preserve_links)?;
        } else {
            if let Ok(existing) = dst_path.symlink_metadata() {
                if is_link_like(&existing) {
                    unlink_link(&dst_path)?;
                } else if existing.is_dir() {
                    fs::remove_dir_all(&dst_path)?;
                }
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
        if preserve_links && is_link_like(&meta) {
            continue;
        }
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

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;
    use tempfile::tempdir;

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn preserve_links_never_deletes_overwrites_or_descends_into_existing_links() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();
        fs::write(root.path().join("target.txt"), "target-original").unwrap();

        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::write(ws.join("sub/in.txt"), "v1").unwrap();
        fs::write(ws.join("file.txt"), "file-v1").unwrap();
        fs::write(ws.join("dirname"), "dir-shadow").unwrap();
        let snap = root.path().join("snap");
        copy_tree(&ws, &snap, true).unwrap();
        assert!(snap.join("sub/in.txt").is_file());

        fs::remove_file(ws.join("file.txt")).unwrap();
        fs::remove_file(ws.join("dirname")).unwrap();
        fs::remove_dir_all(ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(root.path().join("target.txt"), ws.join("file.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("dirname")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("extra-link")).unwrap();

        sync_restore(&snap, &ws, true).unwrap();

        for name in ["file.txt", "dirname", "sub", "extra-link"] {
            let meta = fs::symlink_metadata(ws.join(name)).unwrap();
            assert!(meta.file_type().is_symlink(), "{name} must stay a symlink");
        }
        assert_eq!(read(&root.path().join("target.txt")), "target-original");
        assert_eq!(read(&outside.join("precious.txt")), "precious");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn restore_unlinks_dir_symlink_instead_of_traversing_into_outside_tree() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::write(ws.join("sub/in.txt"), "v1").unwrap();
        fs::write(ws.join("sub/precious.txt"), "snapshot-copy").unwrap();
        let snap = root.path().join("snap");
        copy_tree(&ws, &snap, false).unwrap();

        fs::remove_dir_all(ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("sub")).unwrap();

        sync_restore(&snap, &ws, false).unwrap();

        let meta = fs::symlink_metadata(ws.join("sub")).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(read(&ws.join("sub/in.txt")), "v1");
        assert_eq!(read(&ws.join("sub/precious.txt")), "snapshot-copy");
        assert_eq!(read(&outside.join("precious.txt")), "precious");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn restore_unlinks_dir_symlink_without_deleting_outside_when_snapshot_lacks_it() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join("sub")).unwrap();
        let snap = root.path().join("snap");
        copy_tree(&ws, &snap, false).unwrap();
        fs::remove_dir_all(ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("sub")).unwrap();

        sync_restore(&snap, &ws, false).unwrap();

        let meta = fs::symlink_metadata(ws.join("sub")).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(fs::read_dir(ws.join("sub")).unwrap().count(), 0);
        assert_eq!(read(&outside.join("precious.txt")), "precious");
    }

    #[test]
    fn restore_unlinks_file_symlink_instead_of_writing_through_it() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("file.txt"), "file-v1").unwrap();
        let snap = root.path().join("snap");
        copy_tree(&ws, &snap, false).unwrap();

        fs::remove_file(ws.join("file.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("precious.txt"), ws.join("file.txt")).unwrap();

        sync_restore(&snap, &ws, false).unwrap();

        let meta = fs::symlink_metadata(ws.join("file.txt")).unwrap();
        assert!(meta.is_file() && !meta.file_type().is_symlink());
        assert_eq!(read(&ws.join("file.txt")), "file-v1");
        assert_eq!(read(&outside.join("precious.txt")), "precious");
    }

    #[test]
    fn restore_replaces_symlink_that_shadows_a_snapshot_directory_through_the_public_api() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "precious").unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::write(ws.join("sub/a.txt"), "a").unwrap();
        let mut snapper = WorkspaceSnapshotter::new("b2-regression");
        assert!(snapper.capture(&ws, "before").unwrap());
        fs::remove_dir_all(ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("sub")).unwrap();
        snapper.restore(&ws, "before").unwrap();
        assert_eq!(read(&ws.join("sub/a.txt")), "a");
        assert!(!fs::symlink_metadata(ws.join("sub")).unwrap().file_type().is_symlink());
        assert_eq!(read(&outside.join("precious.txt")), "precious");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn skip_links_leaves_links_out_of_the_snapshot_while_default_mode_keeps_them() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("o.txt"), "o").unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("real.txt"), "real").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(outside.join("o.txt"), ws.join("filelink")).unwrap();

        let skipped = root.path().join("skipped");
        copy_tree(&ws, &skipped, true).unwrap();
        assert!(skipped.join("real.txt").is_file());
        assert!(fs::symlink_metadata(skipped.join("dirlink")).is_err());
        assert!(fs::symlink_metadata(skipped.join("filelink")).is_err());

        let kept = root.path().join("kept");
        copy_tree(&ws, &kept, false).unwrap();
        assert!(fs::symlink_metadata(kept.join("dirlink")).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(kept.join("filelink")).unwrap().file_type().is_symlink());

        let mut total = 0u64;
        assert!(measure_tree(&ws, &mut total, 1024).unwrap());
        assert_eq!(total, 4);
    }

    #[test]
    fn default_restore_still_recreates_snapshot_symlinks_on_unix() {
        let root = tempdir().unwrap();
        let ws = root.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let target = root.path().join("t1");
        fs::write(&target, "t").unwrap();
        std::os::unix::fs::symlink(&target, ws.join("l")).unwrap();
        let snap = root.path().join("snap");
        copy_tree(&ws, &snap, false).unwrap();
        fs::remove_file(ws.join("l")).unwrap();
        fs::write(ws.join("l"), "regular now").unwrap();
        sync_restore(&snap, &ws, false).unwrap();
        assert_eq!(fs::read_link(ws.join("l")).unwrap(), target);
    }
}
