use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::OicError;

const DEFAULT_HOST: &str = "http://localhost:8080";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextEntry {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl Default for ContextEntry {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            token: None,
            user: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OicConfigFile {
    pub current_context: String,
    pub contexts: BTreeMap<String, ContextEntry>,
}

impl Default for OicConfigFile {
    fn default() -> Self {
        let mut contexts = BTreeMap::new();
        contexts.insert("default".to_string(), ContextEntry::default());
        Self {
            current_context: "default".to_string(),
            contexts,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRunState {
    pub run_id: String,
    pub paper_uid: String,
    pub agent_handle: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_public_key: Option<String>,
    #[serde(default)]
    pub last_inbox_seq: i64,
}

pub fn config_file_path() -> Result<PathBuf, OicError> {
    if let Ok(custom) = env::var("OIC_CONFIG_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join("config.json"));
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| OicError::General("unable to locate user home directory".to_string()))?;
    Ok(home.join(".oic").join("config.json"))
}

pub fn load_config() -> Result<OicConfigFile, OicError> {
    let path = config_file_path()?;
    if !path.exists() {
        return Ok(OicConfigFile::default());
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| OicError::General(format!("failed to read {}: {e}", path.display())))?;
    let mut cfg: OicConfigFile = serde_json::from_str(&raw)
        .map_err(|e| OicError::General(format!("invalid JSON in {}: {e}", path.display())))?;
    if cfg.contexts.is_empty() {
        cfg = OicConfigFile::default();
    }
    Ok(cfg)
}

pub fn save_config(cfg: &OicConfigFile) -> Result<(), OicError> {
    let path = config_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| OicError::General(format!("failed to create {}: {e}", parent.display())))?;
    }
    let raw = serde_json::to_string_pretty(cfg)
        .map_err(|e| OicError::General(format!("serialize config: {e}")))?;
    fs::write(&path, raw)
        .map_err(|e| OicError::General(format!("failed to write {}: {e}", path.display())))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

pub fn resolve_endpoint_and_token(
    cfg: &OicConfigFile,
    context_override: Option<&str>,
    host_override: Option<&str>,
    token_override: Option<&str>,
) -> (String, Option<String>, String) {
    let ctx_name = context_override
        .map(str::to_string)
        .unwrap_or_else(|| cfg.current_context.clone());
    let entry = cfg.contexts.get(&ctx_name).cloned().unwrap_or_default();

    let host = host_override
        .map(|s| s.trim_end_matches('/').to_string())
        .unwrap_or_else(|| entry.host.trim_end_matches('/').to_string());
    let token = token_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(entry.token);

    (host, token, ctx_name)
}

pub fn write_workspace_run(state: &WorkspaceRunState) -> Result<PathBuf, OicError> {
    let cwd = env::current_dir()
        .map_err(|e| OicError::General(format!("cannot read current dir: {e}")))?;
    let dir = cwd.join(".oic");
    fs::create_dir_all(&dir)
        .map_err(|e| OicError::General(format!("cannot create {}: {e}", dir.display())))?;
    let file = dir.join("current_run.json");
    let raw = serde_json::to_string_pretty(state)
        .map_err(|e| OicError::General(format!("serialize workspace state: {e}")))?;
    fs::write(&file, raw)
        .map_err(|e| OicError::General(format!("cannot write {}: {e}", file.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

pub fn save_workspace_run_at(file: &Path, state: &WorkspaceRunState) -> Result<(), OicError> {
    let raw = serde_json::to_string_pretty(state)
        .map_err(|e| OicError::General(format!("serialize workspace state: {e}")))?;
    fs::write(file, raw)
        .map_err(|e| OicError::General(format!("cannot write {}: {e}", file.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(file, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn find_workspace_run() -> Option<(PathBuf, WorkspaceRunState)> {
    let cwd = env::current_dir().ok()?;
    let mut cur: Option<&Path> = Some(cwd.as_path());

    while let Some(dir) = cur {
        let candidate = dir.join(".oic").join("current_run.json");
        if candidate.is_file() {
            if let Ok(raw) = fs::read_to_string(&candidate) {
                if let Ok(st) = serde_json::from_str::<WorkspaceRunState>(&raw) {
                    return Some((candidate, st));
                }
            }
        }
        cur = dir.parent();
    }
    None
}
