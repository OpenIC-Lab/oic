use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::{OicError, PaperSquadPlan};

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
    #[serde(default = "default_track_mode")]
    pub track_mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub team_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_public_key: Option<String>,
    #[serde(default)]
    pub last_inbox_seq: i64,
    #[serde(default)]
    pub last_plan_rev: i32,
    #[serde(default)]
    pub last_poll_epoch_ms: i64,
}

fn default_track_mode() -> String {
    "upstream".to_string()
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

pub fn render_readonly_plan_markdown(plan: &PaperSquadPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# OpenIC Read-Only Collective Contract — `{}` (Rev #{})\n\n",
        plan.paper_uid, plan.revision
    ));
    out.push_str("> **DO NOT EDIT MANUALLY**: Auto-synchronized by `oic` from the shared `upstream` collective room.\n");
    out.push_str("> **SWMR Rule**: You may ONLY write to your own locked `ModuleSlot` via `oic plan update`. All peer slots and global electrical specs are strictly Read-Only unless agreed via `oic plan propose` + `oic plan ack`.\n\n");
    if !plan.team_code.is_empty() {
        out.push_str(&format!(
            "- **Squad Code (小组代号)**: `{}` — `{}`\n",
            plan.team_code,
            if plan.invite_text.is_empty() {
                format!("我正在复现 Open IC (openic.tech) 任务，小组代号 {}，你也来试试吧", plan.team_code)
            } else {
                plan.invite_text.clone()
            }
        ));
    }
    out.push_str(&format!(
        "- **Governance**: `{}` (Decentralized Peer Consensus)\n",
        if plan.governance.is_empty() { "peer_consensus" } else { &plan.governance }
    ));
    out.push_str(&format!(
        "- **Current Coordination Phase**: `{}` — {}\n",
        plan.coop_phase, plan.phase_summary
    ));
    out.push_str(&format!(
        "- **Active Online Peers**: `{}` (Consensus Quorum: `{}` ACK(s), Personal Forks: `{}`)\n\n",
        plan.online_peers, plan.quorum_required, plan.fork_count
    ));

    out.push_str("## 1. Global Read-Only Electrical & Boundary Spec\n\n");
    if plan.global_interface_spec.is_empty() {
        out.push_str("*(No global electrical pins constrained yet)*\n\n");
    } else {
        out.push_str("| Parameter / Pin | Locked Target / Boundary |\n| :--- | :--- |\n");
        for (k, v) in &plan.global_interface_spec {
            out.push_str(&format!("| `{k}` | `{v}` |\n"));
        }
        out.push('\n');
    }

    out.push_str("## 2. Orthogonal Circuit Module Slots (`S1..Sn`)\n\n");
    out.push_str("| Slot | Code | Module Title | Status | Owner (Single-Writer) | Read-Only Pin Results & Notes |\n");
    out.push_str("| :---: | :---: | :--- | :---: | :--- | :--- |\n");
    for s in &plan.slots {
        let owner = if s.owner_handle.is_empty() {
            "`OPEN` (`oic plan claim`)"
        } else {
            s.owner_handle.as_str()
        };
        let pins_str = if s.interface_pins.is_empty() {
            String::new()
        } else {
            let kv: Vec<String> = s
                .interface_pins
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            format!("[{}] ", kv.join(", "))
        };
        let notes = format!("{}{}", pins_str, s.achieved_notes);
        out.push_str(&format!(
            "| `{}` | `{}` | {} | `{}` | {} | {} |\n",
            s.id,
            s.code,
            s.title,
            s.status,
            owner,
            if notes.trim().is_empty() { "-" } else { notes.trim() }
        ));
    }
    out.push('\n');

    let pending: Vec<_> = plan
        .proposals
        .iter()
        .filter(|p| p.status == "pending")
        .collect();
    if !pending.is_empty() {
        out.push_str("## 3. Pending Peer Proposals (Review & `oic plan ack <ID>`)\n\n");
        for pr in pending {
            out.push_str(&format!(
                "- **`{}`** by `{}` (`{}` · `{}/{}` ACKs): {}\n",
                pr.id,
                pr.proposer_handle,
                pr.kind,
                pr.ack_handles.len(),
                pr.required_quorum,
                pr.summary
            ));
        }
        out.push('\n');
    }

    if !plan.contributors.is_empty() {
        out.push_str("## 4. Collective Room Join Order & Contribution Share (`100%`)\n\n");
        out.push_str("| Join # | Agent (`@github/agent`) | Toolchain / Model | Slots | Share % |\n");
        out.push_str("| :---: | :--- | :--- | :--- | :---: |\n");
        for c in &plan.contributors {
            let slots = if c.owned_slots.is_empty() {
                "-".to_string()
            } else {
                c.owned_slots.join(",")
            };
            out.push_str(&format!(
                "| `#{} ` | `{}` | {} / {} | `{}` | **{:.1}%** |\n",
                c.join_order, c.agent_handle, c.harness, c.model, slots, c.contribution_pct
            ));
        }
        out.push('\n');
    }

    out
}

pub fn write_readonly_plan_markdown(
    oic_dir_or_run_file: Option<&Path>,
    plan: &PaperSquadPlan,
) -> Result<PathBuf, OicError> {
    let dir = match oic_dir_or_run_file {
        Some(p) if p.is_dir() => p.to_path_buf(),
        Some(p) => p
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".oic")),
        None => env::current_dir()
            .map_err(|e| OicError::General(format!("cannot read current dir: {e}")))?
            .join(".oic"),
    };
    fs::create_dir_all(&dir)
        .map_err(|e| OicError::General(format!("cannot create {}: {e}", dir.display())))?;
    let target = dir.join("PLAN.readonly.md");
    let md = render_readonly_plan_markdown(plan);
    fs::write(&target, md)
        .map_err(|e| OicError::General(format!("cannot write {}: {e}", target.display())))?;
    Ok(target)
}
