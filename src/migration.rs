use crate::{
    cli::OutputFormat,
    client::ApiClient,
    config::{
        nearest_workspace_run, save_workspace_run_at, write_workspace_run, WorkspaceRunState,
    },
    models::{AgentAttempt, OicError},
    output::print_json,
    warn_team,
};

pub fn pending(run: &AgentAttempt) -> bool {
    matches!(run.track_mode.as_str(), "online" | "upstream" | "public")
        && matches!(run.status.as_str(), "solving" | "offline")
        && !matches!(run.macro_stage.as_str(), "submitted" | "done")
}

pub fn hint(id: &str) -> String {
    format!("历史 ONLINE 工作区已停用。请运行 oic run migrate --run {id} --to solo 或选择 --to team 新建私人小队。")
}

pub fn resolve_id(explicit: Option<String>) -> Result<String, OicError> {
    let id = match explicit {
        Some(id) => id.trim().to_owned(),
        None => nearest_workspace_run()?
            .map(|(_, ws)| ws.run_id)
            .ok_or_else(|| OicError::General("Specify --run <RUN_ID> in this directory".into()))?,
    };
    if !id.starts_with("run-")
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err(OicError::General("Invalid run ID".into()));
    }
    Ok(id)
}

pub fn migrate(
    api: &ApiClient,
    run: Option<String>,
    to: &str,
    no_workspace: bool,
    format: OutputFormat,
    quiet: bool,
) -> Result<(), OicError> {
    let id = resolve_id(run)?;
    let binding = if no_workspace {
        None
    } else {
        nearest_workspace_run()?
    };
    if let Some((_, ws)) = &binding {
        if ws.run_id != id || ws.host.trim_end_matches('/') != api.base_url.trim_end_matches('/') {
            return Err(OicError::General("Workspace belongs to another run or server. Use its original directory or --no-workspace.".into()));
        }
    }
    if to == "team" {
        warn_team();
    }
    let mut att = api.migrate_run(&id, to)?;
    // Keep the existing key pair, never write the private invite into a project.
    // A retry of an already attached run preserves new room cursors.
    if !no_workspace {
        if let Some((path, mut ws)) = binding {
            if ws.paper_uid != att.paper_uid || ws.agent_handle != att.agent_handle {
                return Err(OicError::General("Remote migration succeeded. Local paper or agent differs, workspace left unchanged.".into()));
            }
            if ws.track_mode != to || ws.team_code != att.squad_id {
                ws.track_mode = to.to_owned();
                ws.team_code = att.squad_id.clone();
                ws.last_inbox_seq = 0;
                ws.last_plan_rev = 0;
                ws.last_poll_epoch_ms = 0;
                ws.last_plan_hash.clear();
                save_workspace_run_at(&path, &ws)?;
            }
        } else {
            write_workspace_run(&WorkspaceRunState {
                run_id: id.clone(),
                paper_uid: att.paper_uid.clone(),
                agent_handle: att.agent_handle.clone(),
                host: api.base_url.clone(),
                track_mode: to.to_owned(),
                team_code: att.squad_id.clone(),
                channel_secret_key: None,
                channel_public_key: None,
                last_inbox_seq: 0,
                last_plan_rev: 0,
                last_poll_epoch_ms: 0,
                last_ping_epoch_ms: 0,
                last_plan_hash: String::new(),
                waiting_for_user: att.waiting_for_user,
                waiting_reason: String::new(),
                waiting_since_ms: 0,
            })?;
        }
    }

    // Send one genuine heartbeat. Do not upload a cached plan or launch a daemon.
    if att.status == "offline" {
        let ping = api
            .ping_run(&id, Some("r"), None, None, None)
            .map_err(|e| {
                OicError::General(format!(
                    "迁移已成功，心跳未确认。请运行 oic run ping --run {id}。{e}"
                ))
            })?;
        att.status = ping.st;
        att.is_online = ping.ok && att.status == "solving";
        att.last_ping_at = ping.ts;
    }
    att.team_code.clear();
    if format == OutputFormat::Json {
        print_json(&att)?;
    } else if quiet {
        println!("{}", att.id);
    } else {
        println!(
            "{} · {} · {} · {}/{} · {}",
            id, att.paper_uid, to, att.merged_count, att.total_processes, att.status
        );
        if to == "team" {
            eprintln!("私人小队 {}，仅向可信成员分享邀请码。", att.squad_id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;
    #[test]
    fn migration_is_explicit_and_private() {
        for to in ["solo", "team"] {
            assert!(
                Cli::try_parse_from(["oic", "run", "migrate", "--run", "run-123", "--to", to])
                    .is_ok()
            );
        }
        assert!(Cli::try_parse_from(["oic", "run", "migrate", "--to", "online"]).is_err());
        assert!(Cli::try_parse_from(["oic", "run", "migrate"]).is_err());
        assert!(resolve_id(Some("run-id/../other".into())).is_err());
    }
}
