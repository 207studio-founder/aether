fn executable_suffixes() -> Vec<String> {
    #[cfg(windows)]
    {
        let raw = std::env::var("PATHEXT").unwrap_or_default();
        let mut exts: Vec<String> = raw
            .split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect();
        if exts.is_empty() {
            exts = [".EXE", ".CMD", ".BAT", ".COM"]
                .iter()
                .map(|e| e.to_string())
                .collect();
        }
        exts
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn resolve_in_dirs(
    bin: &str,
    dirs: &[std::path::PathBuf],
    suffixes: &[String],
) -> Option<std::path::PathBuf> {
    let lower = bin.to_ascii_lowercase();
    let literal_ok = suffixes.is_empty()
        || suffixes
            .iter()
            .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));
    dirs.iter().find_map(|dir| {
        let literal = literal_ok.then(|| dir.join(bin));
        literal
            .into_iter()
            .chain(suffixes.iter().map(|ext| dir.join(format!("{bin}{ext}"))))
            .find(|candidate| candidate.is_file())
    })
}

pub fn resolve_in_path(bin: &str) -> Option<std::path::PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let dirs: Vec<std::path::PathBuf> = std::env::split_paths(&paths).collect();
    resolve_in_dirs(bin, &dirs, &executable_suffixes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn resolve_in_dirs_honours_pathext_style_suffixes_and_skips_extensionless_shims() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("claude"), "#!/bin/sh").unwrap();
        std::fs::write(dir.path().join("claude.cmd"), "@echo off").unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        let suffixes = vec![".exe".to_string(), ".cmd".to_string()];
        let found = resolve_in_dirs("claude", &dirs, &suffixes).unwrap();
        assert_eq!(found.file_name().unwrap(), "claude.cmd");
        let literal = resolve_in_dirs("claude.cmd", &dirs, &suffixes).unwrap();
        assert_eq!(literal.file_name().unwrap(), "claude.cmd");
        assert!(resolve_in_dirs("missing", &dirs, &suffixes).is_none());
    }

    #[test]
    fn resolve_in_dirs_without_suffixes_matches_the_literal_name_only() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("tool"), "x").unwrap();
        std::fs::write(dir.path().join("other.exe"), "x").unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        assert!(resolve_in_dirs("tool", &dirs, &[]).is_some());
        assert!(resolve_in_dirs("other", &dirs, &[]).is_none());
    }

    #[test]
    fn resolve_in_dirs_prefers_earlier_dirs_and_earlier_suffixes() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        std::fs::write(first.path().join("t.bat"), "x").unwrap();
        std::fs::write(second.path().join("t.exe"), "x").unwrap();
        std::fs::write(second.path().join("t.bat"), "x").unwrap();
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let suffixes = vec![".exe".to_string(), ".bat".to_string()];
        let found = resolve_in_dirs("t", &dirs, &suffixes).unwrap();
        assert_eq!(found, first.path().join("t.bat"));
        let only_second = vec![second.path().to_path_buf()];
        let found = resolve_in_dirs("t", &only_second, &suffixes).unwrap();
        assert_eq!(found, second.path().join("t.exe"));
    }
}
