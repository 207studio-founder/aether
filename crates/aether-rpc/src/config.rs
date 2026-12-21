use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub providers_toml: PathBuf,
    pub vault_dir: PathBuf,
    pub blobs_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub state_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        if let Ok(home) = std::env::var("AETHER_HOME") {
            let root = PathBuf::from(home);
            return Self::from_roots(root.join("config"), root.join("data"));
        }
        let cfg = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("aether");
        let data = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("aether");
        Self::from_roots(cfg, data)
    }

    pub fn from_roots(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        let providers_toml = config_dir.join("providers.toml");
        let vault_dir = data_dir.join("vault");
        let blobs_dir = data_dir.join("blobs");
        let sessions_dir = data_dir.join("sessions");
        let state_dir = data_dir.join("state");
        Self {
            providers_toml,
            vault_dir,
            blobs_dir,
            sessions_dir,
            state_dir,
        }
    }
}
