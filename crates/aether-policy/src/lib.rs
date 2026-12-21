mod hooks;
mod policy;
pub mod sandbox;

pub use hooks::{CancelScope, HookError, HooksConfig};
pub use policy::{
    authorize_operator_root, first_shell_mutation_token, is_mutating_shell_cmd, OperatorRootGuards,
    OperatorRootKind, PolicyError, PolicyGate, SandboxPolicy,
};
pub use sandbox::{
    build_macos_sbpl, build_macos_sbpl_with_vault, effective_capability_line,
    macos_seatbelt_available, sanitize_sbpl_path, SandboxConfig, SandboxError,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn policy_gate_enforces_boundaries() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(matches!(ro.resolve_path("a.txt", true), Err(PolicyError::ReadOnlyViolation(_))));
        assert!(matches!(
            ro.resolve_path("../../etc/passwd", false),
            Err(PolicyError::ReadRootNotAuthorized(_))
        ));
        assert!(matches!(ro.check_shell("rm -rf /"), Err(PolicyError::BlockedCommand(_))));
        assert!(matches!(
            ro.resolve_path(".aether/hooks.toml", true),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        let ww = PolicyGate::new(dir.path(), SandboxPolicy::WorkspaceWrite);
        assert!(matches!(
            ww.resolve_path(".aether/hooks.toml", true),
            Err(PolicyError::ProtectedPath(_))
        ));
        assert!(matches!(
            ww.resolve_path(".git/hooks/pre-commit", true),
            Err(PolicyError::ProtectedPath(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn sbpl_workspace_write_profile_enforces_boundaries() {
        let dir = tempdir().unwrap();
        let sbpl = build_macos_sbpl(dir.path(), SandboxPolicy::WorkspaceWrite).unwrap();
        assert!(sbpl.contains("(deny file-write*)"));
        assert!(sbpl.contains("(allow file-write*"));
        assert!(build_macos_sbpl(std::path::Path::new("/tmp/bad\"path"), SandboxPolicy::WorkspaceWrite).is_err());
        assert!(build_macos_sbpl(std::path::Path::new("/tmp/bad\\path"), SandboxPolicy::WorkspaceWrite).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sbpl_with_vault_enforces_strict_boundaries() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let sbpl =
            build_macos_sbpl_with_vault(dir.path(), SandboxPolicy::WorkspaceWrite, Some(&vault_dir))
                .unwrap();
        assert!(sbpl.contains("(deny file-read*"));
        assert!(sbpl.contains("(deny file-write*"));
        assert!(sbpl.contains(".git/config"));
    }

    #[test]
    fn readonly_policy_blocks_redirects_and_interpreters() {
        let dir = tempdir().unwrap();
        let ro = PolicyGate::new(dir.path(), SandboxPolicy::ReadOnly);
        assert!(matches!(
            ro.check_shell("printf x >out.txt"),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        assert!(matches!(
            ro.check_shell("python3 -c \"open('x','w').write('1')\""),
            Err(PolicyError::ReadOnlyViolation(_))
        ));
        assert!(ro.check_shell("cat README.md").is_ok());
    }

    #[test]
    fn readonly_profile_without_scratch_is_byte_identical() {
        let ws = std::path::Path::new("/nonexistent-aether-ws/project");
        let strict = "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n";
        assert_eq!(build_macos_sbpl(ws, SandboxPolicy::ReadOnly).unwrap(), strict);
        assert_eq!(
            sandbox::build_macos_sbpl_scoped(ws, SandboxPolicy::ReadOnly, None, None).unwrap(),
            strict
        );
        let vault = std::path::Path::new("/nonexistent-aether-vault");
        assert_eq!(
            build_macos_sbpl_with_vault(ws, SandboxPolicy::ReadOnly, Some(vault)).unwrap(),
            sandbox::build_macos_sbpl_scoped(ws, SandboxPolicy::ReadOnly, Some(vault), None).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn operator_roots_add_scratch_allow_and_trailing_read_root_denies() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let vault = root.join("vault");
        let refs = root.join("refs");
        let scratch = root.join("build-scratch");
        for d in [&ws, &vault, &refs, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let deny_refs = format!("(deny file-write* (subpath \"{}\"))\n", refs.display());
        let allow_scratch = format!("(subpath \"{}\")", scratch.display());
        for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
            let base = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            let with_roots = sandbox::build_macos_sbpl_operator(
                &ws,
                policy,
                Some(&vault),
                None,
                std::slice::from_ref(&refs),
                Some(&scratch),
            )
            .unwrap();
            assert!(with_roots.ends_with(&deny_refs), "{policy:?}: {with_roots}");
            assert_eq!(
                with_roots.contains(&allow_scratch),
                policy != SandboxPolicy::FullAccess,
                "{policy:?}: {with_roots}"
            );
            assert!(!base.contains(refs.to_str().unwrap()), "{policy:?}");
            let none = sandbox::build_macos_sbpl_operator(&ws, policy, Some(&vault), None, &[], None).unwrap();
            assert_eq!(none, base, "{policy:?}");
        }
        let ro = sandbox::build_macos_sbpl_operator(
            &ws,
            SandboxPolicy::ReadOnly,
            Some(&vault),
            None,
            &[],
            Some(&scratch),
        )
        .unwrap();
        assert!(
            ro.ends_with(&format!("(deny file-write*)\n(allow file-write* (literal \"/dev/null\") {allow_scratch})\n")),
            "{ro}"
        );
    }

    #[test]
    fn capability_line_is_honest_about_enforcement() {
        let line = |policy, sandbox, available| effective_capability_line(policy, sandbox, available, 0, None);
        let seatbelt = if cfg!(target_os = "macos") { "Seatbelt enforced" } else { "command filtering only · no OS isolation" };
        assert_eq!(line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, true), format!("read-only · {seatbelt}"));
        assert_eq!(
            line(SandboxPolicy::ReadOnly, SandboxConfig::None, true),
            "read-only · command filtering only · no OS isolation"
        );
        assert_eq!(
            line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, false),
            "read-only · command filtering only · no OS isolation"
        );
        assert_eq!(
            line(SandboxPolicy::WorkspaceWrite, SandboxConfig::MacOsSeatbelt, false),
            "workspace-write · Seatbelt unavailable · strict mode refuses exec"
        );
        assert_eq!(line(SandboxPolicy::FullAccess, SandboxConfig::None, false), "full-access · no OS isolation");
        assert_eq!(
            effective_capability_line(
                SandboxPolicy::ReadOnly,
                SandboxConfig::None,
                false,
                2,
                Some(std::path::Path::new("/scratch")),
            ),
            "read-only · command filtering only · no OS isolation · read-roots=2 · write-scratch=/scratch"
        );
        assert_eq!(line(SandboxPolicy::ReadOnly, SandboxConfig::Auto, true).lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_write_and_full_access_profiles_ignore_scratch() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        for policy in [SandboxPolicy::WorkspaceWrite, SandboxPolicy::FullAccess] {
            let with_scratch =
                sandbox::build_macos_sbpl_scoped(&ws, policy, Some(&vault), Some(&scratch)).unwrap();
            let without = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            assert_eq!(with_scratch, without, "{policy:?}");
            assert!(!with_scratch.contains(scratch.to_str().unwrap()), "{policy:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn readonly_profile_allows_only_dev_null_and_isolated_scratch() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let canon = scratch.canonicalize().unwrap();
        let sbpl =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(&canon))
                .unwrap();
        let allow = format!(
            "(deny file-write*)\n(allow file-write* (literal \"/dev/null\") (subpath \"{0}\"))\n(deny file-write* (literal \"{0}\"))\n",
            canon.display()
        );
        assert!(sbpl.ends_with(&allow), "{sbpl}");
        assert_eq!(sbpl.matches("(allow file-write*").count(), 1, "{sbpl}");
        assert_eq!(
            sbpl.matches(&format!("(subpath \"{}\")", canon.display())).count(),
            1,
            "{sbpl}"
        );
        assert!(sbpl.contains("(deny file-read* (subpath"), "{sbpl}");
        assert!(!sbpl.contains("no-sandbox"));
    }

    #[cfg(unix)]
    #[test]
    fn readonly_scratch_overlapping_workspace_vault_or_unsafe_fails_closed() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let ws_inner = ws.join("inner");
        let vault_inner = vault.join("inner");
        let outside = dir.path().join("outside");
        for d in [&ws_inner, &vault_inner, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let strict =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), None).unwrap();
        let build = |scratch: &std::path::Path| {
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(scratch))
                .unwrap()
        };
        assert_eq!(build(&ws), strict);
        assert_eq!(build(&ws_inner), strict);
        assert_eq!(build(dir.path()), strict);
        assert_eq!(build(&vault), strict);
        assert_eq!(build(&vault_inner), strict);
        assert_eq!(build(std::path::Path::new("relative/scratch")), strict);
        assert_eq!(build(&dir.path().join("bad\"quote")), strict);
        assert_eq!(build(&dir.path().join("bad(paren")), strict);
        let link = dir.path().join("link-into-ws");
        std::os::unix::fs::symlink(&ws_inner, &link).unwrap();
        assert_eq!(build(&link), strict);
        assert!(sandbox::readonly_scratch_is_isolated(
            &ws,
            Some(&vault),
            &outside.canonicalize().unwrap()
        ));
        assert_ne!(build(&outside.canonicalize().unwrap()), strict);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_scratch_symlink_or_non_canonical_or_non_dir_yields_strict_profile() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let vault = root.join("vault");
        let outside = root.join("outside");
        for d in [&ws, &vault, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let strict =
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), None).unwrap();
        let build = |scratch: &std::path::Path| {
            sandbox::build_macos_sbpl_scoped(&ws, SandboxPolicy::ReadOnly, Some(&vault), Some(scratch))
                .unwrap()
        };

        let link = root.join("scratch-link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(build(&link), strict);
        assert!(!sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &link));
        assert!(sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &outside));

        let dotdot = outside.join("..").join("outside");
        assert_eq!(build(&dotdot), strict);
        assert!(!sandbox::readonly_scratch_is_isolated(&ws, Some(&vault), &dotdot));

        let file = root.join("scratch-file");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(build(&file), strict);

        assert_eq!(build(&root.join("absent")), strict);

        let pinned = build(&outside);
        assert_ne!(pinned, strict);
        let raw = outside.display();
        assert!(pinned.contains(&format!("(subpath \"{raw}\")")), "{pinned}");
        assert!(pinned.contains(&format!("(deny file-write* (literal \"{raw}\"))")), "{pinned}");
        assert!(pinned.find("(allow file-write*").unwrap() < pinned.find("(deny file-write* (literal").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn only_full_access_profile_exempts_bin_ps_from_sandbox() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let vault = dir.path().join("vault");
        let scratch = dir.path().join("scratch");
        for d in [&ws, &vault, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        let rule = "(allow process-exec (with no-sandbox) (literal \"/bin/ps\"))\n";
        let full = build_macos_sbpl_with_vault(&ws, SandboxPolicy::FullAccess, Some(&vault)).unwrap();
        assert!(full.ends_with(rule), "{full}");
        assert_eq!(full.matches("no-sandbox").count(), 1);
        let vault_deny = full.find("(deny file-read* (subpath").unwrap();
        assert!(vault_deny < full.find(rule).unwrap(), "{full}");
        assert!(full.contains("(deny file-write* (subpath"), "{full}");

        for policy in [SandboxPolicy::ReadOnly, SandboxPolicy::WorkspaceWrite] {
            let plain = build_macos_sbpl_with_vault(&ws, policy, Some(&vault)).unwrap();
            assert!(!plain.contains("no-sandbox"), "{policy:?}: {plain}");
            let scoped =
                sandbox::build_macos_sbpl_scoped(&ws, policy, Some(&vault), Some(&scratch)).unwrap();
            assert!(!scoped.contains("no-sandbox"), "{policy:?}: {scoped}");
        }
    }
}
