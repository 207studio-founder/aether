use aether_policy::{SandboxConfig, SandboxPolicy};
use std::path::PathBuf;

pub(super) fn authorize_operator_roots(
    workspace: &std::path::Path,
    vault_dir: &std::path::Path,
    read_roots: &[PathBuf],
    write_scratch: Option<&std::path::Path>,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), String> {
    let home = dirs::home_dir();
    let ws = workspace
        .canonicalize()
        .map_err(|e| format!("resolve workspace {}: {e}", workspace.display()))?;
    let mut roots: Vec<PathBuf> = Vec::new();
    for raw in read_roots {
        let root = aether_policy::authorize_operator_root(
            raw,
            aether_policy::OperatorRootKind::ReadRoot,
            &aether_policy::OperatorRootGuards {
                workspace: &ws,
                vault_dir: Some(vault_dir),
                home: home.as_deref(),
                disjoint_from: &roots,
            },
        )
        .map_err(|e| e.to_string())?;
        roots.push(root);
    }
    let scratch = match write_scratch {
        Some(raw) => Some(
            aether_policy::authorize_operator_root(
                raw,
                aether_policy::OperatorRootKind::WriteScratch,
                &aether_policy::OperatorRootGuards {
                    workspace: &ws,
                    vault_dir: Some(vault_dir),
                    home: home.as_deref(),
                    disjoint_from: &roots,
                },
            )
            .map_err(|e| e.to_string())?,
        ),
        None => None,
    };
    Ok((roots, scratch))
}

pub(super) fn capability_line(
    policy: SandboxPolicy,
    sandbox: SandboxConfig,
    read_roots: &[PathBuf],
    write_scratch: Option<&std::path::Path>,
) -> String {
    let available = sandbox != SandboxConfig::None && aether_policy::macos_seatbelt_available();
    aether_policy::effective_capability_line(
        policy,
        sandbox,
        available,
        read_roots.len(),
        write_scratch,
    )
}

pub(super) fn exec_status_dir_from_env() -> Option<PathBuf> {
    std::env::var_os(aether_supervisor::EXEC_STATUS_DIR_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.is_dir())
}

pub(super) fn operator_root_args(
    read_roots: &[PathBuf],
    write_scratch: Option<&std::path::Path>,
) -> Vec<String> {
    let mut args = Vec::new();
    for root in read_roots {
        args.push("--read-root".to_string());
        args.push(root.to_string_lossy().into_owned());
    }
    if let Some(dir) = write_scratch {
        args.push("--write-scratch".to_string());
        args.push(dir.to_string_lossy().into_owned());
    }
    args
}
