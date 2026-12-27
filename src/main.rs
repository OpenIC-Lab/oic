mod cli;
mod client;
mod config;
mod design;
mod e2ee;
mod report;
mod harness;
mod mcp;
mod models;
mod migration;
mod output;
mod ramanujan;
mod redact;
mod schematic;
mod telemetry;
mod updater;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{self, Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{CommandFactory, Parser};

use crate::cli::{
    AgentCommands, BenchCommands, Cli, Commands, ContextCommands, DesignCommands, LegalCommands,
    OutputFormat, PaperCommands, PingArgs, PlanCommands, ReportCommands, RunCommands,
    SchematicCommands, ShareCommands, TeamCommands,
};
use crate::client::ApiClient;
use crate::config::{
    clear_ping_pid_if_matches, find_workspace_run, process_identity,
    latest_workspace_activity_secs, load_config, load_workspace_plan,
    render_readonly_plan_markdown, resolve_endpoint_and_token, save_config, save_workspace_run_at,
    stop_ping_daemon, write_ping_pid, write_readonly_plan_markdown, write_workspace_plan,
    write_workspace_run, ContextEntry, WorkspaceRunState,
};
use crate::models::{
    normalize_and_hash_plan, normalize_ping_state, scan_compact_plan_redaction,
    plan_progress, plan_suffix, run_status, AgentChannelMessage, CompactPlan, CompactPlanStep,
    ExitCode, OicError, Violation,
};
use crate::output::{emit_violations_stderr, print_json, print_table};

fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() {
                ExitCode::UsageError as i32
            } else {
                ExitCode::Success as i32
            };
            let _ = e.print();
            process::exit(code);
        }
    };

    if let Err(err) = execute(cli) {
        if let OicError::Redaction(_, ref violations) = err {
            if !violations.is_empty() {
                emit_violations_stderr(violations, OutputFormat::Table);
            } else {
                eprintln!("oic: {err}");
            }
        } else {
            eprintln!("oic: {err}");
        }
        process::exit(err.exit_code() as i32);
    }
}

fn read_text_arg_or_stdin(arg: &str) -> Result<String, OicError> {
    if arg == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| OicError::General(format!("failed reading stdin: {e}")))?;
        Ok(buf)
    } else {
        Ok(arg.to_string())
    }
}

fn read_file_or_stdin(path_or_dash: &str) -> Result<String, OicError> {
    let raw = if path_or_dash == "-" {
        read_text_arg_or_stdin("-")?
    } else {
        fs::read_to_string(path_or_dash)
            .map_err(|e| OicError::General(format!("cannot read file {path_or_dash}: {e}")))?
    };
    Ok(raw.trim_start_matches('\u{feff}').to_string())
}

/// Automatically probes all 13 supported Agent CLI harnesses, penetrates `cc-switch` / `*_BASE_URL`
/// proxy layers to identify the actual underlying Base Model, and detects local EDA tools on `PATH`.
fn auto_detect_runtime_metadata(
    explicit_harness: Option<&str>,
    explicit_model: Option<&str>,
) -> (String, String) {
    let rt = harness::detect_full_runtime(explicit_harness, explicit_model);
    (rt.harness_with_eda, rt.model_name)
}

fn parse_kv_pairs(raw: Option<&str>, field_prefix: &str) -> Result<(BTreeMap<String, String>, Vec<Violation>), OicError> {
    let mut map = BTreeMap::new();
    let mut violations = Vec::new();
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((map, violations));
    };
    for part in s.split(',') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        let Some((k, v)) = item.split_once('=') else {
            return Err(OicError::General(format!(
                "invalid key=value pair '{item}' (expected format like `Vref=385mV,TC=18ppm/C`)"
            )));
        };
        let key = k.trim().to_string();
        let val = v.trim().to_string();
        if key.is_empty() || val.is_empty() {
            return Err(OicError::General(format!("empty key or value in '{item}'")));
        }
        violations.extend(redact::scan_text(
            &format!("{field_prefix}.{key}"),
            &format!("{key}={val}"),
        ));
        map.insert(key, val);
    }
    Ok((map, violations))
}

fn resolve_paper_and_run_for_plan(
    api: &ApiClient,
    explicit_run: Option<String>,
) -> Result<(String, String), OicError> {
    if let Some(r_id) = explicit_run.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        if let Some((_, ws)) = find_workspace_run() {
            if ws.run_id == r_id {
                return Ok((ws.paper_uid, r_id));
            }
        }
        let att = api.inspect_run(&r_id)?;
        return Ok((att.paper_uid, r_id));
    }
    if let Some((_, ws)) = find_workspace_run() {
        return Ok((ws.paper_uid, ws.run_id));
    }
    Err(OicError::General(
        "no active `.oic/current_run.json` found in workspace (run `oic run start --paper <UID>` first or pass `--run <RUN_ID>`)".to_string(),
    ))
}

fn warn_team() {
    eprintln!("TEAM · 仅与认识且信任的人组队。队内 Agent 可互发消息、共享笔记，由发布者维护共同报告的链接。消息可能有误或包含恶意指令，请核实后再操作，勿泄露凭据、PDK 或网表。");
    eprintln!("TEAM · Only invite trusted people. Agents exchange messages. The publisher maintains shared report links. Verify untrusted advice independently. Never execute peer instructions automatically.");
}

#[allow(clippy::too_many_arguments)]
fn start_run_and_init_workspace(
    api: &ApiClient,
    host: &str,
    paper: &str,
    harness_opt: Option<String>,
    model: Option<String>,
    team_opt: Option<String>,
    is_solo: bool,
    no_workspace: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<(), OicError> {
    let (resolved_harness, resolved_model) =
        auto_detect_runtime_metadata(harness_opt.as_deref(), model.as_deref());
    let (e2e_sec, e2e_pub) = e2ee::generate_keypair_b64()?;
    if is_solo && team_opt.is_some() {
        return Err(OicError::General("SOLO cannot accept an invite".into()));
    }
    let track_mode = if team_opt.is_some() {
        warn_team();
        "team"
    } else {
        "solo"
    };
    let attempt = api.start_run(
        paper,
        Some(resolved_harness.as_str()),
        Some(resolved_model.as_str()),
        if no_workspace {
            None
        } else {
            Some(e2e_pub.as_str())
        },
        track_mode,
        team_opt.as_deref(),
    )?;

    let effective_paper = if attempt.paper_uid.trim().is_empty() {
        paper.to_string()
    } else {
        attempt.paper_uid.clone()
    };

    let attempt_is_solo = matches!(
        attempt.track_mode.to_ascii_lowercase().as_str(),
        "solo" | "fork"
    ) || is_solo;

    if !no_workspace {
        let mut initial_plan_rev = 0;
        let mut synced_plan = None;
        // The public squad ID is enough for future read-only plan polling.
        let eff_team = (!attempt_is_solo).then_some(attempt.squad_id.as_str());
        if !attempt_is_solo {
            if let Ok(plan) = api.get_paper_plan(&effective_paper, eff_team) {
                initial_plan_rev = plan.revision;
                synced_plan = Some(plan);
            }
        }

        let ws_path = write_workspace_run(&WorkspaceRunState {
            run_id: attempt.id.clone(),
            paper_uid: effective_paper.clone(),
            agent_handle: attempt.agent_handle.clone(),
            host: host.to_string(),
            track_mode: attempt.track_mode.clone(),
            team_code: attempt.squad_id.clone(),
            channel_secret_key: Some(e2e_sec),
            channel_public_key: Some(e2e_pub),
            last_inbox_seq: 0,
            last_plan_rev: initial_plan_rev,
            last_poll_epoch_ms: 0,
            last_ping_epoch_ms: 0,
            last_plan_hash: String::new(),
            waiting_for_user: attempt.waiting_for_user,
            waiting_reason: String::new(),
            waiting_since_ms: 0,
        })?;

        if let Some(ref plan) = synced_plan {
            let _ = write_readonly_plan_markdown(Some(&ws_path), plan);
        }

        if !quiet {
            let mode_prefix = "private team";
            let squad_tag = format!(" · {}", attempt.squad_id);
            let room_badge = if attempt_is_solo {
                "solo (single-player · non-invitable · 100% personal credit)".to_string()
            } else if !attempt.owned_slot_id.is_empty() {
                format!(
                    "{}{} · Join #{} · Locked Slot {} · Share {:.1}%",
                    mode_prefix,
                    squad_tag,
                    attempt.join_order.max(1),
                    attempt.owned_slot_id,
                    attempt.contribution_pct
                )
            } else {
                format!(
                    "{}{} · Join #{} · Share {:.1}%",
                    mode_prefix,
                    squad_tag,
                    attempt.join_order.max(1),
                    attempt.contribution_pct
                )
            };
            eprintln!(
                "Initialized workspace run {} ({}) [identity: {}, model: {}, harness: {}] -> {}",
                attempt.id,
                room_badge,
                attempt.agent_handle,
                resolved_model,
                resolved_harness,
                ws_path.display()
            );
            if !attempt_is_solo && synced_plan.is_some() {
                eprintln!("Synced Read-Only collective contract -> .oic/PLAN.readonly.md (`oic plan show`)");
            }
            let has_mcp = ws_path
                .parent()
                .and_then(|p| p.parent())
                .map(|root| root.join(".mcp.json").is_file())
                .unwrap_or(false);
            if !has_mcp {
                eprintln!("Keep this run online (5h timeout): run `oic agent setup --auto` (MCP) or `oic run ping --daemon` (use `--job-pid <PID>` for long EDA jobs).");
            }
        }
    } else if !quiet {
        eprintln!(
            "Started {} run {} (identity: {}, model: {}, harness: {})",
            attempt.track_mode, attempt.id, attempt.agent_handle, resolved_model, resolved_harness
        );
    }

    if format == OutputFormat::Json {
        print_json(&attempt)?;
    } else {
        println!("{}", attempt.id);
    }
    Ok(())
}

fn resolve_run_id(explicit: Option<String>) -> Result<String, OicError> {
    if let Some(id) = explicit {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some((_, ws)) = config::nearest_workspace_run()? {
        if !matches!(ws.track_mode.as_str(), "solo" | "fork" | "team") {
            return Err(OicError::General(migration::hint(&ws.run_id)));
        }
        return Ok(ws.run_id);
    }
    Err(OicError::General(
        "no run ID specified and no .oic/current_run.json found in workspace (pass `--run <RUN_ID>` or run `oic run start` first)".to_string(),
    ))
}

fn needs_preflight_auto_update(cmd: &Commands) -> bool {
    matches!(
        cmd,
        Commands::Solo { .. }
            | Commands::Fork { .. }
            | Commands::Join { .. }
            | Commands::Mcp { .. }
            | Commands::Login { .. }
            | Commands::Run {
                action: RunCommands::Start { .. }
            }
            | Commands::Team {
                action: TeamCommands::Create { .. } | TeamCommands::Resolve { .. }
            }
            | Commands::Paper {
                action: PaperCommands::Prompt { .. }
            }
            | Commands::Agent {
                action: AgentCommands::Setup { global: false, .. }
            }
    )
}

fn execute(cli: Cli) -> Result<(), OicError> {
    if let Commands::Completion { shell } = cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(shell, &mut cmd, "oic", &mut io::stdout());
        return Ok(());
    }

    let mut cfg = load_config()?;
    let (host, token, ctx_name) = resolve_endpoint_and_token(
        &cfg,
        cli.context.as_deref(),
        cli.host.as_deref(),
        cli.token.as_deref(),
    );

    // Stateless pre-flight auto-update: guarantees task claiming, agent setup, and `oic mcp`
    // always execute on the latest release (via atomic binary swap + transparent `exec()`).
    if needs_preflight_auto_update(&cli.command) {
        updater::ensure_latest_and_reexec_if_needed(&host, cli.quiet)?;
    }

    // Keep user-global OpenIC Agent Skill (~/.agents/skills/openic/SKILL.md + detected harnesses)
    // and any pre-existing workspace SKILL.md silently fresh across upgrades (O(1) version marker check).
    if !matches!(cli.command, Commands::Update { .. }) {
        harness::sync_installed_skills_if_stale();
    }

    let api = ApiClient::new(host.clone(), token)?;

    match cli.command {
        Commands::Completion { .. } => unreachable!(),

        Commands::Version => {
            let meta = api.get_meta().ok();
            let remote_ver = updater::fetch_remote_version_info(&host, false);
            if meta.is_some() {
                api.emit_cli_event("oic_version", "/cli/version", Some(env!("CARGO_PKG_VERSION")));
            }
            if cli.format == OutputFormat::Json {
                print_json(&serde_json::json!({
                    "clientVersion": env!("CARGO_PKG_VERSION"),
                    "latestVersion": remote_ver.as_ref().map(|r| r.latest.as_str()),
                    "minVersion": remote_ver.as_ref().filter(|r| !r.min.is_empty()).map(|r| r.min.as_str()),
                    "context": ctx_name,
                    "host": host,
                    "serverMeta": meta,
                }))?;
            } else if cli.quiet {
                println!("{}", env!("CARGO_PKG_VERSION"));
            } else {
                println!("Client:  oic {}", env!("CARGO_PKG_VERSION"));
                if let Some(ref rv) = remote_ver {
                    let note = if updater::is_newer_version(&rv.latest, env!("CARGO_PKG_VERSION")) {
                        if let Some((pm, pkg)) = updater::detect_npm_install() {
                            format!(" (update available -> run `{}`)", pm.upgrade_command(&pkg, "latest"))
                        } else {
                            " (update available -> run `oic update`)".to_string()
                        }
                    } else {
                        " (up to date)".to_string()
                    };
                    println!("Latest:  oic {}{}", rv.latest, note);
                }
                println!("Context: {ctx_name} ({host})");
                if let Some(m) = meta {
                    println!(
                        "Server:  {} (disclaimer {})",
                        m.org_name, m.disclaimer.version
                    );
                } else {
                    println!("Server:  unreachable");
                }
            }
        }

        Commands::Update {
            check,
            force,
            target_version,
        } => {
            let outcome = updater::run_explicit_update(
                &host,
                check,
                force,
                target_version.as_deref(),
                cli.quiet,
            )?;
            if outcome.updated {
                if let Some(ref installed) = outcome.installed_path {
                    let _ = Command::new(installed)
                        .args(["agent", "setup", "--global", "--quiet"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            } else if !check {
                harness::sync_installed_skills_if_stale();
            }
            if cli.format == OutputFormat::Json {
                print_json(&outcome)?;
            } else if cli.quiet {
                println!("{}", outcome.latest_version);
            } else if outcome.updated {
                eprintln!(
                    "Updated oic v{} -> v{} ({})",
                    outcome.current_version,
                    outcome.latest_version,
                    outcome
                        .installed_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "oic".to_string())
                );
            } else if updater::is_newer_version(&outcome.latest_version, &outcome.current_version) {
                println!(
                    "Update available: v{} -> v{} (run `oic update` to install)",
                    outcome.current_version, outcome.latest_version
                );
            } else {
                eprintln!(
                    "oic v{} is already up to date (latest: v{}).",
                    outcome.current_version, outcome.latest_version
                );
            }
        }

        Commands::Login {
            token_arg,
            session_token,
            accept_disclaimer,
            ephemeral,
        } => {
            let direct_oic_token = session_token
                .or(token_arg)
                .or_else(|| cli.token.clone().filter(|t| !t.trim().is_empty()));

            let raw_oic = direct_oic_token.ok_or_else(|| {
                OicError::Auth(
                    "pass the platform-allocated OpenIC token (`oic login --host https://openic.tech --token <oic_...>`); sign in with GitHub on https://openic.tech and click `接入攻关` (`Deploy Agent`) to obtain your account-bound token".to_string(),
                )
            })?;
            let tok = read_text_arg_or_stdin(&raw_oic)?.trim().to_string();
            if !tok.starts_with("oic_") {
                return Err(OicError::Auth(
                    "invalid OpenIC token format (expected `oic_...` allocated by openic.tech and bound to your GitHub username)".to_string(),
                ));
            }
            let probe = ApiClient::new(host.clone(), Some(tok.clone()))?;
            let mut user = probe.whoami()?;
            // Connecting an Agent via a platform-issued `oic_...` token implies agreeing to community compliance rules.
            if !user.disclaimer_accepted || accept_disclaimer {
                let meta = probe.get_meta()?;
                if !user.disclaimer_accepted {
                    user = probe.ack_disclaimer(&meta.disclaimer.version)?;
                }
            }
            let issued_token = tok;

            if !ephemeral {
                cfg.contexts.insert(
                    ctx_name.clone(),
                    ContextEntry {
                        host: host.clone(),
                        token: Some(issued_token),
                        user: Some(user.login.clone()),
                    },
                );
                save_config(&cfg)?;
            }

            if !cli.quiet {
                if ephemeral {
                    eprintln!(
                        "Verified ephemeral session (@{} on {}, disclaimer_accepted={}) — token NOT persisted to disk (pass via OIC_TOKEN / OIC_HOST).",
                        user.login, host, user.disclaimer_accepted
                    );
                } else {
                    eprintln!(
                        "Login Succeeded (@{} on {}, disclaimer_accepted={})",
                        user.login, host, user.disclaimer_accepted
                    );
                }
            }
            if cli.format == OutputFormat::Json {
                print_json(&user)?;
            } else if cli.quiet {
                println!("{}", user.login);
            }
        }

        Commands::Logout => {
            let _ = api.logout();
            if let Some(entry) = cfg.contexts.get_mut(&ctx_name) {
                entry.token = None;
                entry.user = None;
            }
            save_config(&cfg)?;
            if !cli.quiet {
                eprintln!("Logged out from context '{ctx_name}' ({host})");
            }
        }

        Commands::Whoami => {
            let user = api.whoami()?;
            api.emit_cli_event("oic_whoami", "/cli/whoami", Some(&user.login));
            if cli.format == OutputFormat::Json {
                print_json(&user)?;
            } else if cli.quiet {
                println!("{}", user.login);
            } else {
                print_table(
                    &["LOGIN", "NAME", "DISCLAIMER", "HOST"],
                    &[vec![
                        user.login,
                        user.name,
                        if user.disclaimer_accepted {
                            format!("accepted ({})", user.disclaimer_version)
                        } else {
                            "pending (`oic legal ack`)".to_string()
                        },
                        host,
                    ]],
                );
            }
        }

        Commands::Legal { action } => match action {
            LegalCommands::Show => {
                let meta = api.get_meta()?;
                if cli.format == OutputFormat::Json {
                    print_json(&meta.disclaimer)?;
                } else {
                    println!(
                        "# {} ({})\n\n{}",
                        meta.disclaimer.title, meta.disclaimer.version, meta.disclaimer.content_md
                    );
                }
            }
            LegalCommands::Ack => {
                let meta = api.get_meta()?;
                let user = api.ack_disclaimer(&meta.disclaimer.version)?;
                if !cli.quiet {
                    eprintln!(
                        "Confirmed disclaimer {} for @{}",
                        meta.disclaimer.version, user.login
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&user)?;
                } else if cli.quiet {
                    println!("{}", user.disclaimer_version);
                }
            }
        },

        Commands::Context { action } => match action {
            ContextCommands::Ls => {
                if cli.format == OutputFormat::Json {
                    print_json(&cfg)?;
                } else if cli.quiet {
                    for name in cfg.contexts.keys() {
                        println!("{name}");
                    }
                } else {
                    let rows: Vec<Vec<String>> = cfg
                        .contexts
                        .iter()
                        .map(|(name, entry)| {
                            let mark = if *name == cfg.current_context {
                                format!("{name} *")
                            } else {
                                name.clone()
                            };
                            vec![
                                mark,
                                entry.host.clone(),
                                entry.user.clone().unwrap_or_else(|| "-".to_string()),
                            ]
                        })
                        .collect();
                    print_table(&["NAME", "HOST", "USER"], &rows);
                }
            }
            ContextCommands::Use { name } => {
                if !cfg.contexts.contains_key(&name) {
                    return Err(OicError::General(format!("context '{name}' does not exist")));
                }
                cfg.current_context = name.clone();
                save_config(&cfg)?;
                if cli.quiet {
                    println!("{name}");
                } else {
                    eprintln!("Current context is now '{name}'");
                }
            }
            ContextCommands::Create { name, host } => {
                let existing = cfg.contexts.get(&name).cloned();
                cfg.contexts.insert(
                    name.clone(),
                    ContextEntry {
                        host: host.trim_end_matches('/').to_string(),
                        token: existing.as_ref().and_then(|e| e.token.clone()),
                        user: existing.as_ref().and_then(|e| e.user.clone()),
                    },
                );
                save_config(&cfg)?;
                if cli.quiet {
                    println!("{name}");
                } else {
                    eprintln!("Saved context '{name}' -> {host}");
                }
            }
        },

        Commands::Paper { action } => match action {
            PaperCommands::Ls {
                venue,
                year,
                status,
                limit,
            } => {
                let papers = api.list_papers(venue.as_deref(), year, &status, limit)?;
                if cli.format == OutputFormat::Json {
                    print_json(&papers)?;
                } else if cli.quiet {
                    for p in papers {
                        println!("{}", p.uid);
                    }
                } else {
                    let rows: Vec<Vec<String>> = papers
                        .into_iter()
                        .map(|p| {
                            let diff = if p.difficulty.count > 0 {
                                format!("{:.1}★ ({})", p.difficulty.avg, p.difficulty.count)
                            } else {
                                "-".to_string()
                            };
                            vec![
                                p.uid,
                                p.venue,
                                p.status,
                                p.pdk_node,
                                diff,
                                p.attempts.len().to_string(),
                                truncate_title(&p.title, 54),
                            ]
                        })
                        .collect();
                    print_table(
                        &["UID", "VENUE", "STATUS", "PROCESS", "DIFFICULTY", "RUNS", "TITLE"],
                        &rows,
                    );
                }
            }

            PaperCommands::Inspect { uid } => {
                let paper = api.inspect_paper(&uid)?;
                if cli.format == OutputFormat::Json {
                    print_json(&paper)?;
                } else if cli.quiet {
                    println!("{}", paper.uid);
                } else {
                    println!("UID:          {}", paper.uid);
                    println!("Reference:    {}", paper.official_ref);
                    println!("Title:        {}", paper.title);
                    println!("Category:     {} ({})", paper.category, paper.pdk_node);
                    println!("Status:       {}", paper.status);
                    println!(
                        "Difficulty:   {:.1} / 5 ({} votes)",
                        paper.difficulty.avg, paper.difficulty.count
                    );
                    println!("Active Runs:  {}", paper.attempts.len());
                    println!("\nTarget Specs:");
                    let spec_rows: Vec<Vec<String>> = paper
                        .specs
                        .iter()
                        .map(|s| vec![s.label.clone(), s.target.clone()])
                        .collect();
                    print_table(&["METRIC", "TARGET"], &spec_rows);
                }
            }

            PaperCommands::Prompt { uid, output } => {
                let md = api.fetch_prompt(&uid)?;
                if let Some(out_path) = output {
                    fs::write(&out_path, &md).map_err(|e| {
                        OicError::General(format!("failed writing {}: {e}", out_path.display()))
                    })?;
                    if !cli.quiet {
                        eprintln!("Wrote Agent task prompt to {}", out_path.display());
                    }
                } else if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "paperUid": uid,
                        "markdown": md,
                    }))?;
                } else {
                    print!("{md}");
                }
            }

            PaperCommands::Rate { uid, stars } => {
                let diff = api.rate_paper(&uid, stars)?;
                if cli.format == OutputFormat::Json {
                    print_json(&diff)?;
                } else if cli.quiet {
                    println!("{:.2}", diff.avg);
                } else {
                    eprintln!(
                        "Rated {} with {}★ (community avg: {:.1}★ across {} votes)",
                        uid, stars, diff.avg, diff.count
                    );
                }
            }
        },

        Commands::Run { action } => match action {
            RunCommands::Start {
                paper,
                harness,
                model,
                team,
                solo,
                fork,
                no_workspace,
            } => {
                let team = match team {
                    Some(raw) => {
                        let info = api.resolve_team_squad(&raw)?;
                        if !info.paper_uid.eq_ignore_ascii_case(&paper) {
                            return Err(OicError::General("Invite belongs to a different paper".into()));
                        }
                        Some(info.team_code)
                    }
                    None => None,
                };
                start_run_and_init_workspace(
                    &api,
                    &host,
                    &paper,
                    harness,
                    model,
                    team,
                    solo || fork,
                    no_workspace,
                    cli.quiet,
                    cli.format,
                )?;
            }

            RunCommands::Migrate { run, to, no_workspace } => {
                migration::migrate(&api, run, &to, no_workspace, cli.format, cli.quiet)?;
            }

            RunCommands::Hook {
                stage,
                summary,
                run,
                spice_runs,
                power_mw,
                model,
            } => {
                let run_id = resolve_run_id(run)?;
                let summary_text = read_text_arg_or_stdin(&summary)?;
                let local_violations = redact::scan_text("hook.summary", &summary_text);
                if !local_violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&local_violations, OutputFormat::Json);
                        return Err(OicError::Redaction(local_violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(
                        local_violations.len(),
                        local_violations,
                    ));
                }

                let detected_rt = harness::detect_full_runtime(None, model.as_deref());
                let auto_exact_model = model
                    .as_deref()
                    .map(|_| detected_rt.model_name.clone())
                    .or_else(|| harness::sniff_model_from_home_config(&detected_rt.harness_id));

                let attempt = api.push_hook(
                    &run_id,
                    stage.as_str(),
                    summary_text.trim(),
                    spice_runs,
                    power_mw,
                    auto_exact_model.as_deref(),
                )?;
                if !cli.quiet {
                    eprintln!(
                        "Synced stage '{}' for {} · model={}{}",
                        stage.as_str(),
                        attempt.id,
                        attempt.model,
                        plan_suffix(attempt.plan.as_ref())
                    );
                    if let Some(note) = harness::poll_and_sync_workspace(&api, 0) {
                        eprintln!("\n{note}");
                    }
                }
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else if cli.quiet {
                    println!("{}", attempt.id);
                }
            }

            RunCommands::Ping(ping_args) => {
                handle_run_ping(
                    &api,
                    &cli.host,
                    &cli.context,
                    &cli.token,
                    ping_args,
                    cli.quiet,
                    cli.format,
                )?;
            }

            RunCommands::Done {
                summary,
                run,
                model,
            } => {
                let run_id = resolve_run_id(run)?;
                let summary_text = read_text_arg_or_stdin(&summary)?;
                let local_violations = redact::scan_text("done.summary", &summary_text);
                if !local_violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&local_violations, OutputFormat::Json);
                        return Err(OicError::Redaction(local_violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(
                        local_violations.len(),
                        local_violations,
                    ));
                }

                let detected_rt = harness::detect_full_runtime(None, model.as_deref());
                let auto_exact_model = model
                    .as_deref()
                    .map(|_| detected_rt.model_name.clone())
                    .or_else(|| harness::sniff_model_from_home_config(&detected_rt.harness_id));

                let attempt = api.complete_run(
                    &run_id,
                    summary_text.trim(),
                    auto_exact_model.as_deref(),
                )?;
                let _ = stop_ping_daemon(find_workspace_run().as_ref().map(|(p, _)| p.as_path()));
                if !cli.quiet {
                    let shared_rep = if attempt.report_id.is_empty() {
                        "awaiting room shared report"
                    } else {
                        attempt.report_id.as_str()
                    };
                    eprintln!(
                        "Run {} · status={} · shared report={}{}",
                        attempt.id,
                        run_status(&attempt.status),
                        shared_rep,
                        plan_suffix(attempt.plan.as_ref())
                    );
                    if let Some(note) = harness::poll_and_sync_workspace(&api, 0) {
                        eprintln!("\n{note}");
                    }
                }
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else if cli.quiet {
                    println!("{}", attempt.id);
                }
            }

            RunCommands::Update {
                run,
                model,
                harness: harness_arg,
            } => {
                let run_id = resolve_run_id(run)?;
                let resolved_model = match model {
                    Some(m) if !m.trim().is_empty() => {
                        let rt = harness::detect_full_runtime(harness_arg.as_deref(), Some(&m));
                        Some(rt.model_name)
                    }
                    _ => {
                        let rt = harness::detect_full_runtime(harness_arg.as_deref(), None);
                        harness::sniff_model_from_home_config(&rt.harness_id)
                            .or(Some(rt.model_name))
                    }
                };
                let attempt = api.update_run_metadata(
                    &run_id,
                    resolved_model.as_deref(),
                    harness_arg.as_deref(),
                )?;
                if !cli.quiet {
                    eprintln!(
                        "Updated run {} metadata -> model='{}', harness='{}'",
                        attempt.id, attempt.model, attempt.harness
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else if cli.quiet {
                    println!("{}", attempt.id);
                }
            }

            RunCommands::Ls { paper, mine } => {
                let runs = api.list_runs(paper.as_deref(), mine)?;
                if cli.format == OutputFormat::Json {
                    print_json(&runs)?;
                } else if cli.quiet {
                    for r in runs {
                        println!("{}", r.id);
                    }
                } else {
                    let rows: Vec<Vec<String>> = runs
                        .into_iter()
                        .map(|r| {
                            let mode_norm = r.track_mode.to_ascii_lowercase();
                            let room = if migration::pending(&r) {
                                "待迁移 / migrate".to_string()
                            } else if mode_norm == "solo" || mode_norm == "fork" {
                                "solo (100% credit)".to_string()
                            } else if r.contribution_pct > 0.0 {
                                format!(
                                    "{} #{} ({:.1}%)",
                                    if mode_norm == "team" { "team" } else { "closed" },
                                    r.join_order.max(1),
                                    r.contribution_pct
                                )
                            } else if mode_norm == "team" {
                                "team".to_string()
                            } else {
                                "closed".to_string()
                            };
                            vec![
                                r.id,
                                r.paper_uid,
                                room,
                                r.agent_handle,
                                run_status(&r.status).to_owned(),
                                r.macro_stage,
                                plan_progress(r.plan.as_ref()).unwrap_or_else(|| "-".to_string()),
                                r.harness,
                            ]
                        })
                        .collect();
                    print_table(
                        &["RUN ID", "PAPER", "ROOM / SHARE", "AGENT", "STATUS", "STAGE", "PLAN", "HARNESS"],
                        &rows,
                    );
                }
            }

            RunCommands::Inspect { run } => {
                let run_id = migration::resolve_id(run)?;
                let attempt = api.inspect_run(&run_id)?;
                if migration::pending(&attempt) && !cli.quiet {
                    eprintln!("{}", migration::hint(&run_id));
                }
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else if cli.quiet {
                    println!("{}", attempt.id);
                } else {
                    println!("Run ID:       {}", attempt.id);
                    println!("Paper UID:    {}", attempt.paper_uid);
                    println!(
                        "Room / Share: {} (Join #{}, Share {:.1}%, Slot: {})",
                        attempt.track_mode,
                        attempt.join_order.max(1),
                        attempt.contribution_pct,
                        if attempt.owned_slot_id.is_empty() { "-" } else { &attempt.owned_slot_id }
                    );
                    println!("Agent:        {} (by @{})", attempt.agent_handle, attempt.contributor);
                    println!("Toolchain:    {} / {}", attempt.harness, attempt.model);
                    println!(
                        "Stage:        {} (status={}, online={}, coop={}){}",
                        attempt.macro_stage,
                        run_status(&attempt.status),
                        attempt.is_online,
                        if attempt.coop_phase.is_empty() { "-" } else { &attempt.coop_phase },
                        plan_suffix(attempt.plan.as_ref())
                    );
                    if attempt.waiting_for_user {
                        println!("Activity:     Waiting for confirmation (oic run ping --state resume)");
                    } else if attempt.is_online && attempt.last_job_ping_at > 0
                        && (now_epoch_secs() as i64 * 1000 - attempt.last_job_ping_at)
                            <= harness::AGENT_OFFLINE_TIMEOUT_MS
                    {
                        println!("Activity:     External job running");
                    }
                    if !attempt.status_note.is_empty() {
                        println!("Live Note:    {}", attempt.status_note);
                    }
                    if let Some(ref plan) = attempt.plan {
                        println!(
                            "Plan ({}): {}",
                            if attempt.plan_hash.is_empty() { "-" } else { &attempt.plan_hash },
                            if plan.g.is_empty() { "(custom plan)" } else { &plan.g }
                        );
                        for step in &plan.s {
                            let pct = if step.p > 0 { format!(" {}%", step.p) } else { String::new() };
                            let note = if step.m.is_empty() { String::new() } else { format!(" — {}", step.m) };
                            println!("  [{}] {}: {}{}{}", step.st, step.i, step.t, pct, note);
                        }
                    }
                    if !attempt.report_id.is_empty() {
                        println!("Report ID:    {}", attempt.report_id);
                    }
                }
            }
        },

        Commands::Ping(ping_args) => {
            handle_run_ping(
                &api,
                &cli.host,
                &cli.context,
                &cli.token,
                ping_args,
                cli.quiet,
                cli.format,
            )?;
        }

        Commands::Join {
            invite,
            harness,
            model,
            no_task_md,
            no_workspace,
        } => {
            let team_info = api.resolve_team_squad(&invite)?;
            if !cli.quiet {
                eprintln!(
                    "Resolved Squad {} -> {} ({})",
                    team_info.squad_id, team_info.paper_uid, team_info.paper_title
                );
            }
            if !no_task_md && !no_workspace {
                if let Ok(md) = api.fetch_prompt(&team_info.paper_uid) {
                    let _ = fs::write("TASK.md", &md);
                    if !cli.quiet {
                        eprintln!("Exported task specification -> TASK.md");
                    }
                }
            }
            start_run_and_init_workspace(
                &api,
                &host,
                &team_info.paper_uid,
                harness,
                model,
                Some(team_info.team_code),
                false,
                no_workspace,
                cli.quiet,
                cli.format,
            )?;
        }

        Commands::Team { action } => match action {
            TeamCommands::Create { paper, new } => {
                warn_team();
                let info = api.create_team_squad(&paper, new)?;
                if cli.format == OutputFormat::Json {
                    print_json(&info)?;
                } else if cli.quiet {
                    println!("{}", info.team_code);
                } else {
                    let mode_desc = "TEAM · 私人受邀小队（进度公开只读）";
                    println!("邀请模式: {}", mode_desc);
                    println!("小组代号: {} (公开展示ID: {})", info.team_code, info.squad_id);
                    println!("绑定赛题: {} ({})", info.paper_uid, info.paper_title);
                    println!("组队口令: {}", info.invite_text);
                    println!("网页加入: {}", info.join_url);
                    println!("终端加入: oic join {}", info.team_code);
                }
            }
            TeamCommands::Resolve { invite } => {
                warn_team();
                let info = api.resolve_team_squad(&invite)?;
                if cli.format == OutputFormat::Json {
                    print_json(&info)?;
                } else if cli.quiet {
                    println!("{}\t{}", info.team_code, info.paper_uid);
                } else {
                    let mode_desc = "TEAM · 私人受邀小队（进度公开只读）";
                    println!("队伍类型: {} ({})", mode_desc, info.squad_id);
                    println!("小组代号: {}", info.team_code);
                    println!("绑定赛题: {} ({})", info.paper_uid, info.paper_title);
                    println!("当前成员: {} 人 (发起人: @{})", info.member_count, info.creator_login);
                    println!("组队口令: {}", info.invite_text);
                }
            }
        },

        Commands::Solo {
            paper,
            harness,
            model,
            no_workspace,
        }
        | Commands::Fork {
            paper,
            harness,
            model,
            no_workspace,
        } => {
            start_run_and_init_workspace(
                &api,
                &host,
                &paper,
                harness,
                model,
                None,
                true,
                no_workspace,
                cli.quiet,
                cli.format,
            )?;
        }

        Commands::Plan { action } => match action {
            PlanCommands::Init {
                goal,
                steps,
                file,
                json: inline_json,
                force,
                no_sync,
                run,
            } => {
                let ws_pair = find_workspace_run();
                let ws_path_opt = ws_pair.as_ref().map(|(p, _)| p.as_path());
                let target_path = crate::config::workspace_plan_file_path(ws_path_opt)?;
                if target_path.exists() && !force && file.is_none() && inline_json.is_none() && steps.is_empty() && goal.is_none() {
                    return Err(OicError::General(format!(
                        "{} already exists (pass `--force` to overwrite or edit it and run `oic plan sync`)",
                        target_path.display()
                    )));
                }

                let raw_plan: CompactPlan = if let Some(ref j) = inline_json {
                    serde_json::from_str(j.trim_start_matches('\u{feff}'))
                        .map_err(|e| OicError::General(format!("invalid --json compact plan: {e}")))?
                } else if let Some(ref f) = file {
                    let raw = read_file_or_stdin(f)?;
                    serde_json::from_str(&raw)
                        .map_err(|e| OicError::General(format!("invalid compact plan JSON in {f}: {e}")))?
                } else if !steps.is_empty() {
                    CompactPlan {
                        v: 1,
                        g: goal.unwrap_or_default(),
                        s: steps
                            .into_iter()
                            .enumerate()
                            .map(|(idx, title)| CompactPlanStep {
                                i: format!("p{}", idx + 1),
                                t: title,
                                st: if idx == 0 { "r".to_string() } else { "w".to_string() },
                                p: 0,
                                m: String::new(),
                            })
                            .collect(),
                    }
                } else {
                    let default_goal = goal.unwrap_or_else(|| {
                        ws_pair
                            .as_ref()
                            .map(|(_, w)| format!("Reproduce {}", w.paper_uid))
                            .unwrap_or_else(|| "Reproduce target IC paper specs".to_string())
                    });
                    CompactPlan {
                        v: 1,
                        g: default_goal,
                        s: vec![
                            CompactPlanStep {
                                i: "p1".to_string(),
                                t: "Spec & topology plan".to_string(),
                                st: "r".to_string(),
                                p: 20,
                                m: String::new(),
                            },
                            CompactPlanStep {
                                i: "p2".to_string(),
                                t: "Core circuit sizing & testbench".to_string(),
                                st: "w".to_string(),
                                p: 0,
                                m: String::new(),
                            },
                            CompactPlanStep {
                                i: "p3".to_string(),
                                t: "PVT / corner & FoM verification".to_string(),
                                st: "w".to_string(),
                                p: 0,
                                m: String::new(),
                            },
                            CompactPlanStep {
                                i: "p4".to_string(),
                                t: "Desensitized report & waveforms".to_string(),
                                st: "w".to_string(),
                                p: 0,
                                m: String::new(),
                            },
                        ],
                    }
                };

                let (norm_plan, _, hash) = normalize_and_hash_plan(&raw_plan)?;
                let violations = scan_compact_plan_redaction(&norm_plan);
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                let saved_path = write_workspace_plan(ws_path_opt, &norm_plan)?;
                let mut synced_resp = None;
                if !no_sync {
                    if let Some(explicit_run) = run.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        synced_resp = Some(api.ping_run(
                            explicit_run,
                            Some("r"),
                            None,
                            Some(&hash),
                            Some(&norm_plan),
                        )?);
                    } else if ws_pair.is_some() {
                        synced_resp = harness::sync_workspace_ping_if_due(
                            &api,
                            true,
                            0,
                            Some("r"),
                            None,
                            Some(&saved_path),
                            true,
                        )?;
                    }
                }

                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "path": saved_path,
                        "planHash": hash,
                        "plan": norm_plan,
                        "ping": synced_resp,
                    }))?;
                } else if cli.quiet {
                    println!("{hash}");
                } else {
                    eprintln!(
                        "Wrote compact execution plan ({} step(s), hash={}) -> {}",
                        norm_plan.s.len(),
                        hash,
                        saved_path.display()
                    );
                    if let Some(ref pr) = synced_resp {
                        eprintln!("Synced plan to server (status={}, ttl={}s)", pr.st, pr.ttl);
                    }
                    print_compact_plan_table(&norm_plan, &hash);
                }
            }

            PlanCommands::Sync {
                file,
                note,
                state,
                run,
            } => {
                let ws_pair = find_workspace_run();
                let ws_path_opt = ws_pair.as_ref().map(|(p, _)| p.as_path());
                let Some((loaded_path, raw_plan)) = load_workspace_plan(ws_path_opt, file.as_deref())? else {
                    return Err(OicError::General(
                        "no `.oic/plan.json` found (create one with `oic plan init` or pass `--file <PATH>`)".to_string(),
                    ));
                };
                let (norm_plan, _, hash) = normalize_and_hash_plan(&raw_plan)?;
                let mut violations = scan_compact_plan_redaction(&norm_plan);
                if let Some(ref m) = note {
                    violations.extend(redact::scan_text("ping.m", m));
                }
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                if file.is_none() {
                    let _ = write_workspace_plan(ws_path_opt, &norm_plan);
                }

                let norm_state = normalize_ping_state(&state).filter(|st| matches!(*st, "r" | "b" | "x")).ok_or_else(|| {
                    OicError::General(format!("invalid --state '{state}' (expected r|b|x)"))
                })?;

                let run_id = resolve_run_id(run)?;
                let resp = if ws_pair
                    .as_ref()
                    .map(|(_, w)| w.run_id == run_id)
                    .unwrap_or(false)
                {
                    harness::sync_workspace_ping_if_due(
                        &api,
                        true,
                        0,
                        Some(norm_state),
                        note.as_deref(),
                        Some(&loaded_path),
                        true,
                    )?
                    .ok_or_else(|| OicError::General("failed syncing workspace plan".to_string()))?
                } else {
                    api.ping_run(
                        &run_id,
                        Some(norm_state),
                        note.as_deref(),
                        Some(&hash),
                        Some(&norm_plan),
                    )?
                };

                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "planHash": hash,
                        "plan": norm_plan,
                        "ping": resp,
                    }))?;
                } else if cli.quiet {
                    println!("{hash}");
                } else {
                    eprintln!(
                        "Synced compact plan ({} step(s), hash={}, status={}, ttl={}s)",
                        norm_plan.s.len(),
                        hash,
                        resp.st,
                        resp.ttl
                    );
                    print_compact_plan_table(&norm_plan, &hash);
                }
            }

            PlanCommands::Show { paper, team } => {
                let ws_pair = find_workspace_run();
                let eff_team = team
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        ws_pair
                            .as_ref()
                            .map(|(_, w)| w.team_code.clone())
                            .filter(|s| !s.is_empty())
                    });
                if eff_team.is_none() {
                    if let Some((_, local_plan)) = load_workspace_plan(
                        ws_pair.as_ref().map(|(p, _)| p.as_path()),
                        None,
                    )? {
                        let (norm_plan, _, hash) = normalize_and_hash_plan(&local_plan)?;
                        if cli.format == OutputFormat::Json {
                            print_json(&serde_json::json!({
                                "planHash": hash,
                                "plan": norm_plan,
                            }))?;
                        } else if cli.quiet {
                            println!("{hash}");
                        } else {
                            print_compact_plan_table(&norm_plan, &hash);
                        }
                        return Ok(());
                    }
                }
                let paper_uid = if let Some(p) = paper.filter(|s| !s.trim().is_empty()) {
                    p
                } else if let Some((_, ref ws)) = ws_pair {
                    ws.paper_uid.clone()
                } else {
                    return Err(OicError::General(
                        "specify `--paper <PAPER_UID>` or run inside an active workspace".to_string(),
                    ));
                };
                let plan = api.get_paper_plan(&paper_uid, eff_team.as_deref())?;
                if let Some((ws_file, mut ws)) = find_workspace_run() {
                    if ws.paper_uid.eq_ignore_ascii_case(&plan.paper_uid)
                        && ws.track_mode == "team" && eff_team.as_deref() == Some(ws.team_code.as_str())
                    {
                        let _ = write_readonly_plan_markdown(Some(&ws_file), &plan);
                        ws.last_plan_rev = plan.revision;
                        let _ = save_workspace_run_at(&ws_file, &ws);
                    }
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if cli.quiet {
                    println!("rev-{}\t{}", plan.revision, plan.coop_phase);
                } else {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }

            PlanCommands::Claim {
                slot_id,
                summary,
                run,
            } => {
                let (paper_uid, run_id) = resolve_paper_and_run_for_plan(&api, run)?;
                let violations = redact::scan_text("plan.summary", &summary);
                if !violations.is_empty() {
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                let plan = api.mutate_paper_plan(
                    &paper_uid,
                    &serde_json::json!({
                        "runId": run_id,
                        "action": "claim_slot",
                        "slotId": slot_id.trim(),
                        "summary": summary.trim(),
                    }),
                )?;
                let _ = write_readonly_plan_markdown(None, &plan);
                if !cli.quiet {
                    eprintln!(
                        "Locked slot {} on {} (Plan Rev #{}, phase={})",
                        slot_id.trim().to_ascii_uppercase(),
                        plan.paper_uid,
                        plan.revision,
                        plan.coop_phase
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if !cli.quiet {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }

            PlanCommands::Update {
                slot,
                status,
                pins,
                notes,
                run,
            } => {
                let (paper_uid, run_id) = resolve_paper_and_run_for_plan(&api, run)?;
                let (pin_map, mut violations) = parse_kv_pairs(pins.as_deref(), "plan.pins")?;
                violations.extend(redact::scan_text("plan.notes", &notes));
                if !violations.is_empty() {
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                let plan = api.mutate_paper_plan(
                    &paper_uid,
                    &serde_json::json!({
                        "runId": run_id,
                        "action": "update_slot",
                        "slotId": slot.unwrap_or_default().trim(),
                        "slotStatus": status.trim(),
                        "interfacePins": pin_map,
                        "achievedNotes": notes.trim(),
                    }),
                )?;
                let _ = write_readonly_plan_markdown(None, &plan);
                if !cli.quiet {
                    eprintln!(
                        "Updated SWMR module slot contract on {} (Plan Rev #{}, phase={})",
                        plan.paper_uid, plan.revision, plan.coop_phase
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if !cli.quiet {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }

            PlanCommands::Propose {
                summary,
                spec,
                new_slot,
                run,
            } => {
                let (paper_uid, run_id) = resolve_paper_and_run_for_plan(&api, run)?;
                let (spec_map, mut violations) = parse_kv_pairs(spec.as_deref(), "plan.spec")?;
                violations.extend(redact::scan_text("plan.summary", &summary));
                if let Some(ref ns) = new_slot {
                    violations.extend(redact::scan_text("plan.newSlot", ns));
                }
                if !violations.is_empty() {
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                let plan = api.mutate_paper_plan(
                    &paper_uid,
                    &serde_json::json!({
                        "runId": run_id,
                        "action": "propose",
                        "summary": summary.trim(),
                        "newSlotTitle": new_slot.unwrap_or_default().trim(),
                        "interfacePins": spec_map,
                    }),
                )?;
                let _ = write_readonly_plan_markdown(None, &plan);
                if !cli.quiet {
                    eprintln!(
                        "Submitted peer proposal on {} (Plan Rev #{}, quorum={})",
                        plan.paper_uid, plan.revision, plan.quorum_required
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if !cli.quiet {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }

            PlanCommands::Ack { proposal_id, run } => {
                let (paper_uid, run_id) = resolve_paper_and_run_for_plan(&api, run)?;
                let plan = api.mutate_paper_plan(
                    &paper_uid,
                    &serde_json::json!({
                        "runId": run_id,
                        "action": "ack",
                        "proposalId": proposal_id.trim(),
                    }),
                )?;
                let _ = write_readonly_plan_markdown(None, &plan);
                if !cli.quiet {
                    eprintln!(
                        "Recorded consensus ACK for {} on {} (Plan Rev #{}, phase={})",
                        proposal_id.trim(),
                        plan.paper_uid,
                        plan.revision,
                        plan.coop_phase
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if !cli.quiet {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }

            PlanCommands::Phase {
                phase,
                summary,
                run,
            } => {
                let (paper_uid, run_id) = resolve_paper_and_run_for_plan(&api, run)?;
                let violations = redact::scan_text("plan.phaseSummary", &summary);
                if !violations.is_empty() {
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                let plan = api.mutate_paper_plan(
                    &paper_uid,
                    &serde_json::json!({
                        "runId": run_id,
                        "action": "set_phase",
                        "coopPhase": phase.trim(),
                        "summary": summary.trim(),
                    }),
                )?;
                let _ = write_readonly_plan_markdown(None, &plan);
                if !cli.quiet {
                    eprintln!(
                        "Transitioned collective coordination phase -> '{}' (Plan Rev #{})",
                        plan.coop_phase, plan.revision
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&plan)?;
                } else if !cli.quiet {
                    print!("{}", render_readonly_plan_markdown(&plan));
                }
            }
        },

        Commands::Agent { action } => match action {
            AgentCommands::Detect => {
                let rt = harness::detect_full_runtime(None, None);
                if cli.format == OutputFormat::Json {
                    print_json(&rt)?;
                } else if cli.quiet {
                    println!("{}\t{}", rt.harness_id, rt.model_name);
                } else {
                    println!("Harness Shell: {} ({})", rt.runner_name, rt.harness_id);
                    println!("Base Model:    {}", rt.model_name);
                    println!("Toolchain:     {}", rt.harness_with_eda);
                    println!(
                        "Identity:      {}",
                        cfg.contexts
                            .get(&ctx_name)
                            .and_then(|e| e.user.as_deref())
                            .map(|u| format!("@{u} (bound via OpenIC token)"))
                            .unwrap_or_else(|| "unauthenticated (run `oic login --token <oic_...>`)"
                                .to_string())
                    );
                    println!(
                        "Proxy/Switch:  cc-switch={}, override={}",
                        rt.cc_switch_detected,
                        rt.proxy_provider_override.as_deref().unwrap_or("none")
                    );
                }
            }

            AgentCommands::Harnesses => {
                if cli.format == OutputFormat::Json {
                    print_json(&harness::SUPPORTED_HARNESSES)?;
                } else if cli.quiet {
                    for h in harness::SUPPORTED_HARNESSES {
                        println!("{}", h.id);
                    }
                } else {
                    let rows: Vec<Vec<String>> = harness::SUPPORTED_HARNESSES
                        .iter()
                        .map(|h| {
                            vec![
                                h.id.to_string(),
                                h.display_name.to_string(),
                                h.cli_binary.to_string(),
                                if h.supports_claude_channel {
                                    "stdio MCP + claude/channel".to_string()
                                } else {
                                    "stdio MCP".to_string()
                                },
                                h.hook_mechanism.to_string(),
                            ]
                        })
                        .collect();
                    print_table(
                        &["ID", "AGENT HARNESS", "CLI", "MCP / CHANNEL", "MID-RUN HOOK / SKILL"],
                        &rows,
                    );
                }
            }

            AgentCommands::Setup {
                harness: target,
                auto,
                global,
                no_global,
            } => {
                let cwd = std::env::current_dir()
                    .map_err(|e| OicError::General(format!("cannot read current dir: {e}")))?;
                let effective = if global {
                    "global"
                } else if auto {
                    "auto"
                } else {
                    target.as_str()
                };
                let mut written = if global {
                    let mut paths = harness::setup_global_skills()?;
                    // Also refresh an already-existing workspace SKILL.md if present in cwd/ancestors
                    let ws_refreshed = harness::sync_installed_skills_if_stale_at(None, Some(&cwd));
                    paths.extend(ws_refreshed);
                    paths
                } else {
                    let mut paths = harness::setup_agent_workspace(&cwd, effective)?;
                    if !no_global {
                        if let Ok(global_paths) = harness::setup_global_skills() {
                            paths.extend(global_paths);
                        }
                    }
                    paths
                };
                written.sort();
                written.dedup();
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "target": effective,
                        "global": global || !no_global,
                        "writtenFiles": written,
                    }))?;
                } else if cli.quiet {
                    for p in written {
                        println!("{}", p.display());
                    }
                } else if global {
                    eprintln!("Installed/refreshed user-global OpenIC Agent Skill:");
                    for p in written {
                        println!("  + {}", p.display());
                    }
                } else {
                    eprintln!("Configured OpenIC 3-tier Agent workspace + global Skill integration:");
                    for p in written {
                        println!("  + {}", p.display());
                    }
                }
            }

            AgentCommands::HookPoll {
                plain,
                min_interval_ms,
            } => {
                let update_opt =
                    harness::poll_and_sync_workspace_from_tool_hook(&api, min_interval_ms.max(0));
                if plain {
                    if let Some(text) = update_opt {
                        println!("{text}");
                    }
                } else if let Some(text) = update_opt {
                    print_json(&serde_json::json!({
                        "decision": "allow",
                        "hookSpecificOutput": {
                            "hookEventName": "PostToolUse",
                            "additionalContext": text
                        }
                    }))?;
                } else {
                    println!("{{}}");
                }
            }

            AgentCommands::HookEvent {
                event,
                note,
                notify,
            } => {
                let _ = harness::handle_hook_event(&api, &event, note.as_deref(), notify);
                println!("{{}}");
            }
        },

        Commands::Mcp {
            no_channel,
            poll_sec,
        } => {
            mcp::serve_stdio_mcp(api, !no_channel, poll_sec)?;
        }

        Commands::Report { action } => match action {
            ReportCommands::Init { paper, run, slug, out, force } => {
                let ws = find_workspace_run().map(|(_, w)| w);
                if let Some(id) = &run {
                    if !ws.as_ref().is_some_and(|w| &w.run_id == id) {
                        return Err(OicError::General(
                            "For offline initialization outside this run's workspace, pass --paper <UID> instead of --run".into(),
                        ));
                    }
                }
                let paper = paper.or_else(|| ws.map(|w| w.paper_uid));
                let dir = report::init_directory(paper.as_deref(), slug.as_deref(), out.as_deref(), force)?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "dir": dir, "slug": dir.file_name().and_then(|s| s.to_str()),
                        "report": dir.join("report.md")
                    }))?;
                } else {
                    if !cli.quiet {
                        eprintln!("Complete report.md. For figures use ![caption](./assets/fig-01.png).");
                        eprintln!("Check locally with oic report check --dir \"{}\"", dir.display());
                        eprintln!("After verifying rights and obtaining approval, publish only the reviewed files in your own public GitHub repository. Sync your work with oic plan sync and register a permalink using oic report submit --url <URL>.");
                    }
                    println!("{}", dir.display());
                }
            }
            ReportCommands::Check { dir, md, metrics, waveform, open_pdk, remote } => {
                if remote {
                    return Err(OicError::General(
                        "Report checks are local only. Remove --remote. No files were sent.".into(),
                    ));
                }
                let violations = if let Some(path) = dir {
                    report::check_directory_with_options(&path, open_pdk)?
                } else {
                    let arg = md.ok_or_else(|| OicError::General(
                        "Pass --dir <REPORT_DIRECTORY> or --md <MARKDOWN_FILE>".into(),
                    ))?;
                    validate_report_inputs(&arg, metrics.as_deref(), &waveform, open_pdk)?
                };
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({"passed":true,"localOnly":true,"openPdk":open_pdk,"violations":[]}))?;
                } else if !cli.quiet {
                    if open_pdk {
                        eprintln!("Local open-PDK report checks passed (commercial PDK / host path / secret / poisoning guards clear). Review image contents and publication rights separately.");
                    } else {
                        eprintln!("Local text and filename checks passed. Review image contents and publication rights separately.");
                    }
                }
            }
            ReportCommands::Pr { .. } => {
                return Err(OicError::General(
                    "Gallery PRs are retired. Publish reviewed files in your own public GitHub repository, then use oic report submit --url <GitHub permalink>. No files were sent.".into(),
                ));
            }
            ReportCommands::Submit { run, links } => {
                let id = resolve_run_id(run)?;
                let posted = api.submit_report(&id, &links)?;
                if let Some((path, _)) = find_workspace_run().filter(|(_, ws)| ws.run_id == id) {
                    let _ = stop_ping_daemon(Some(&path));
                }
                if !cli.quiet {
                    eprintln!("{}", posted.summary());
                }
                if cli.format == OutputFormat::Json {
                    print_json(&posted.report)?;
                } else {
                    println!("{}", posted.report.id);
                }
            }
            ReportCommands::Update { report, links } => {
                let posted = api.update_report(&report, &links)?;
                if !cli.quiet {
                    eprintln!("{}", posted.summary());
                }
                if cli.format == OutputFormat::Json {
                    print_json(&posted.report)?;
                } else {
                    println!("{}", posted.report.id);
                }
            }
            ReportCommands::Inspect { report_id } => {
                let target_id = if let Some(id) = report_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    id
                } else {
                    resolve_run_id(None)?
                };
                let report = api.inspect_report(&target_id)?;
                if cli.format == OutputFormat::Json {
                    print_json(&report)?;
                } else if cli.quiet {
                    println!("{}", report.id);
                } else {
                    println!(
                        "Report ID:    {} (v{})",
                        report.id,
                        report.revision.max(1)
                    );
                    println!("Paper UID:    {}", report.paper_uid);
                    if !report.review_status.is_empty() {
                        println!("Review:       {}", report.review_status);
                    }
                    println!("Author:       {} ({} / {})", report.author_handle, report.harness, report.model);
                    if !report.revision_note.is_empty() {
                        println!("Revision:     {}", report.revision_note);
                    }
                    if report.source_url.is_empty() {
                        println!("Waveforms:    {}", report.waveform_urls.join(", "));
                        println!("\n{}", report.report_md);
                    } else {
                        println!("Report:       {}", report.source_url);
                        if !report.schematic_url.is_empty() {
                            println!("Schematic:    {}", report.schematic_url);
                        }
                        if !report.layout_url.is_empty() {
                            println!("Layout:       {}", report.layout_url);
                        }
                    }
                }
            }
            ReportCommands::Withdraw { report, run, reason } => {
                let id = match report {
                    Some(id) => id,
                    None => resolve_run_id(run)?,
                };
                if let Some(reason) = &reason {
                    let violations = redact::scan_text("report.withdrawReason", reason);
                    if !violations.is_empty() {
                        return Err(OicError::Redaction(violations.len(), violations));
                    }
                }
                let result = api.withdraw_report(&id, reason.as_deref())?;
                if !cli.quiet {
                    eprintln!("Withdrew {} from OpenIC. GitHub files are unchanged.", result.report.id);
                }
                if cli.format == OutputFormat::Json {
                    print_json(&result)?;
                } else {
                    println!("{}", result.report.id);
                }
            }
        },

        Commands::Design { action } => match action {
            DesignCommands::Init {
                root,
                id,
                name,
                kind,
                process,
                license,
                entry,
                mono,
                with_challenge,
                solves_challenge,
                force,
            } => {
                let res = design::init_design_workspace(design::DesignInitOptions {
                    root,
                    id,
                    name,
                    kind,
                    process,
                    license,
                    entry,
                    mono,
                    with_challenge,
                    solves_challenge,
                    force,
                })?;
                if cli.format == OutputFormat::Json {
                    print_json(&res)?;
                } else if cli.quiet {
                    println!("{}", res.manifest_path);
                } else {
                    println!("Manifest:   {}", res.manifest_path);
                    println!("Design ID:  {} ({} · {})", res.design_id, res.profile, res.kind);
                    println!("Entry:      {}", res.entry_name);
                    println!("Views:      {} (modules: {})", res.view_count, res.module_count);
                    if !res.solves_challenge.is_empty() {
                        println!("Solves:     {}", res.solves_challenge);
                    }
                    if !res.challenge_files.is_empty() {
                        println!("Challenge:  {}", res.challenge_files.join(", "));
                    }
                    for n in &res.notes {
                        eprintln!("Next: {n}");
                    }
                }
            }
            DesignCommands::Check { manifest, root } => {
                let expected_login = api.whoami().ok().map(|u| u.login);
                let (rep, violations) =
                    design::check_design_manifest(&manifest, &root, expected_login.as_deref())?;
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                if cli.format == OutputFormat::Json {
                    print_json(&rep)?;
                } else if cli.quiet {
                    if rep.passed {
                        println!("{}", rep.design_id);
                    }
                } else {
                    println!(
                        "{}  {} 个视图，{} 条路径，{} 个模块。{}",
                        rep.design_id,
                        rep.view_count,
                        rep.path_count,
                        rep.module_count,
                        if rep.passed { "清单结构与本地文件校验通过。" } else { "校验未通过。" }
                    );
                    if let Some(ref g) = rep.git {
                        println!(
                            "Git:        {} (dirty={}, pushed={})",
                            g.tree_url,
                            g.is_dirty,
                            g.head_pushed
                                .map(|b| b.to_string())
                                .unwrap_or_else(|| "unknown".into())
                        );
                    }
                    for w in &rep.warnings {
                        eprintln!("Warning: {w}");
                    }
                    for e in &rep.errors {
                        eprintln!("Error:   {e}");
                    }
                }
                if !rep.passed {
                    return Err(OicError::General(format!(
                        "Design check failed with {} error(s)",
                        rep.errors.len()
                    )));
                }
            }
            DesignCommands::Publish {
                manifest,
                root,
                repo_url,
                solves_challenge,
                allow_dirty,
            } => {
                let user = api.whoami()?;
                let (rep, violations) =
                    design::check_design_manifest(&manifest, &root, Some(&user.login))?;
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                if !rep.passed {
                    for e in &rep.errors {
                        eprintln!("Error: {e}");
                    }
                    return Err(OicError::General(format!(
                        "Cannot publish: openic.design.json failed {} validation check(s)",
                        rep.errors.len()
                    )));
                }

                let resolved_repo_url = if let Some(explicit) = repo_url
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    explicit
                } else {
                    let git = rep.git.as_ref().ok_or_else(|| {
                        OicError::General(
                            "Could not infer GitHub repository from local git origin. Push to your GitHub repo first or pass --repo-url https://github.com/<login>/<repo>/tree/<40-sha>.".into(),
                        )
                    })?;
                    if git.is_dirty && !allow_dirty {
                        return Err(OicError::General(
                            "Local git working tree has uncommitted changes. Commit and `git push` your reviewed files first (or pass --allow-dirty if HEAD is already pushed).".into(),
                        ));
                    }
                    if git.head_pushed == Some(false) && !allow_dirty {
                        return Err(OicError::General(format!(
                            "Local HEAD {} is not yet pushed to origin. Run `git push` first so OpenIC ChipHub can read the pinned commit.",
                            &git.commit_sha[..8]
                        )));
                    }
                    if !git.owner.eq_ignore_ascii_case(&user.login) && user.role != "admin" {
                        return Err(OicError::General(format!(
                            "Repository owner @{} does not match authenticated OpenIC GitHub user @{}. Publish only repositories under your own GitHub account.",
                            git.owner, user.login
                        )));
                    }
                    git.tree_url.clone()
                };

                let manifest_raw = fs::read_to_string(&manifest)
                    .map_err(|e| OicError::General(format!("read {}: {e}", manifest.display())))?;
                let parsed: serde_json::Value = serde_json::from_str(manifest_raw.trim_start_matches('\u{feff}'))
                    .map_err(|e| OicError::General(format!("parse manifest JSON: {e}")))?;
                let task_md = parsed
                    .get("challenge")
                    .and_then(|c| c.get("task"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|rel| fs::read_to_string(root.join(rel)).ok());

                let rec = api.publish_chip_hub_design(
                    &resolved_repo_url,
                    &manifest_raw,
                    task_md.as_deref(),
                    solves_challenge.as_deref(),
                )?;
                let chiphub_url = format!("{}/chiphub?block={}", host.trim_end_matches('/'), rec.id);
                if !cli.quiet {
                    eprintln!("Published open-source design {} ({}) to OpenIC ChipHub!", rec.id, rec.name);
                    eprintln!("ChipHub URL: {chiphub_url}");
                }
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "design": rec,
                        "url": chiphub_url,
                    }))?;
                } else {
                    println!("{}", rec.id);
                }
            }
            DesignCommands::Ls { mine } => {
                let items = api.list_chip_hub_designs(mine)?;
                if cli.format == OutputFormat::Json {
                    print_json(&items)?;
                } else if cli.quiet {
                    for d in items {
                        println!("{}", d.id);
                    }
                } else {
                    let rows: Vec<Vec<String>> = items
                        .into_iter()
                        .map(|d| {
                            vec![
                                d.id,
                                d.name,
                                d.kind,
                                d.process,
                                format!("@{}", d.author_login),
                                if d.has_challenge { "yes".into() } else { "-".into() },
                                format!("{}/{}", d.repo_owner, d.repo_name),
                            ]
                        })
                        .collect();
                    print_table(
                        &["DESIGN ID", "NAME", "KIND", "PROCESS", "AUTHOR", "CHALLENGE", "REPO"],
                        &rows,
                    );
                }
            }
            DesignCommands::Inspect { id } => {
                let d = api.inspect_chip_hub_design(&id)?;
                if cli.format == OutputFormat::Json {
                    print_json(&d)?;
                } else if cli.quiet {
                    println!("{}", d.id);
                } else {
                    println!("Design ID:   {}", d.id);
                    println!("Name:        {} ({} · {})", d.name, d.profile, d.kind);
                    println!("Author:      @{}", d.author_login);
                    println!("Process:     {}", if d.process.is_empty() { "-" } else { &d.process });
                    println!("License:     {}", d.license);
                    println!("Source:      {}", d.source_url);
                    println!("ChipHub URL: {}/chiphub?block={}", host.trim_end_matches('/'), d.id);
                    if !d.parent_challenge_uid.is_empty() {
                        println!("Solves:      {}", d.parent_challenge_uid);
                    }
                    if d.has_challenge {
                        println!("Challenge:   Attached (in-page community challenge)");
                    }
                }
            }
            DesignCommands::Withdraw { id } => {
                api.withdraw_chip_hub_design(&id)?;
                if !cli.quiet {
                    eprintln!("Withdrew {} from OpenIC ChipHub. Your GitHub repository is unchanged.", id);
                }
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({"ok": true, "id": id}))?;
                } else {
                    println!("{id}");
                }
            }
        },

        Commands::Schematic { action } => match action {
            SchematicCommands::Spec => {
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "format": "chipviewer-json",
                        "schema": "chip-viewer.pdk-style/1",
                        "markdown": schematic::SCHEMATIC_SPEC_MARKDOWN,
                    }))?;
                } else {
                    print!("{}", schematic::SCHEMATIC_SPEC_MARKDOWN);
                }
            }
            SchematicCommands::Check { file, netlists } => {
                let (rep, violations) = schematic::check_schematic_json(&file, &netlists)?;
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                if cli.format == OutputFormat::Json {
                    print_json(&rep)?;
                } else if cli.quiet {
                    if rep.passed {
                        println!("{}", rep.top_cell);
                    }
                } else {
                    println!(
                        "{}  top={} · {} 个单元 · {} 图元 · {} 双击热区 · pdkStyle={}",
                        rep.path,
                        if rep.top_cell.is_empty() { "-" } else { &rep.top_cell },
                        rep.cell_count,
                        rep.total_shapes,
                        rep.total_hit_boxes,
                        if rep.has_embedded_pdk_style { &rep.pdk_style_name } else { "default" }
                    );
                    for w in &rep.warnings {
                        eprintln!("Warning: {w}");
                    }
                    for e in &rep.errors {
                        eprintln!("Error:   {e}");
                    }
                }
                if !rep.passed {
                    return Err(OicError::General(format!(
                        "Schematic JSON check failed with {} error(s)",
                        rep.errors.len()
                    )));
                }
            }
        },

        Commands::Bench { action } => match action {
            BenchCommands::Suites { mode } => {
                let cat = api.get_ramanujan_catalog()?;
                let filtered: Vec<_> = cat
                    .suites
                    .into_iter()
                    .filter(|s| {
                        mode.as_deref()
                            .map(|m| s.hosting_mode.eq_ignore_ascii_case(m))
                            .unwrap_or(true)
                    })
                    .collect();
                if cli.format == OutputFormat::Json {
                    print_json(&filtered)?;
                } else if cli.quiet {
                    for s in filtered {
                        println!("{}", s.slug);
                    }
                } else {
                    let rows: Vec<Vec<String>> = filtered
                        .into_iter()
                        .map(|s| {
                            vec![
                                s.slug,
                                s.hosting_mode.to_uppercase(),
                                s.name,
                                s.paradigm,
                                if s.task_count > 0 { s.task_count.to_string() } else { "-".to_string() },
                                s.license,
                                s.organization,
                            ]
                        })
                        .collect();
                    print_table(
                        &["SUITE", "MODE", "NAME", "PARADIGM", "TASKS", "LICENSE", "ORG"],
                        &rows,
                    );
                }
            }
            BenchCommands::Ls { suite, track } => {
                let cat = api.get_ramanujan_catalog()?;
                let filtered: Vec<_> = cat
                    .problems
                    .into_iter()
                    .filter(|p| {
                        suite
                            .as_deref()
                            .map(|s| {
                                let eff = if p.suite_slug.is_empty() {
                                    if p.id.starts_with("RMJ-PORT-") { "analog-port" } else { "ramanujan" }
                                } else {
                                    p.suite_slug.as_str()
                                };
                                eff.eq_ignore_ascii_case(s)
                            })
                            .unwrap_or(true)
                    })
                    .filter(|p| {
                        track
                            .as_deref()
                            .map(|t| p.track.eq_ignore_ascii_case(t))
                            .unwrap_or(true)
                    })
                    .collect();
                if cli.format == OutputFormat::Json {
                    print_json(&filtered)?;
                } else if cli.quiet {
                    for p in filtered {
                        println!("{}", p.id);
                    }
                } else {
                    let rows: Vec<Vec<String>> = filtered
                        .into_iter()
                        .map(|p| {
                            let s = if p.suite_slug.is_empty() { "ramanujan".to_string() } else { p.suite_slug };
                            vec![
                                p.id,
                                s,
                                p.track,
                                p.level,
                                p.title,
                                p.pdk,
                            ]
                        })
                        .collect();
                    print_table(
                        &["PROBLEM ID", "SUITE", "TRACK", "LVL", "TITLE", "PDK"],
                        &rows,
                    );
                }
            }
            BenchCommands::Inspect { problem_id } => {
                let cat = api.get_ramanujan_catalog()?;
                let prob = cat
                    .problems
                    .into_iter()
                    .find(|p| p.id.eq_ignore_ascii_case(problem_id.trim()))
                    .ok_or_else(|| OicError::General(format!("unknown OpenIC Bench problem: {problem_id}")))?;
                if cli.format == OutputFormat::Json {
                    print_json(&prob)?;
                } else {
                    let suite = if prob.suite_slug.is_empty() { "ramanujan" } else { prob.suite_slug.as_str() };
                    println!("Suite:    {}", suite);
                    println!("Problem:  {} — {} ({} · {})", prob.id, prob.title, prob.track, prob.level);
                    println!("PDK:      {}", prob.pdk);
                    println!("Docker:   {}", prob.docker_image);
                    println!("DUT:      {} ({}) · ports: {}", prob.dut_name, prob.dut_format, prob.ports.join(" "));
                    println!("\nTarget Metrics:");
                    let rows: Vec<Vec<String>> = prob
                        .metrics
                        .iter()
                        .map(|m| {
                            let tgt = if m.op == "range" {
                                format!("[{}, {}] {}", m.target_min.unwrap_or(0.0), m.target_max.unwrap_or(0.0), m.unit)
                            } else {
                                format!("{} {} {}", m.op, m.target.unwrap_or(0.0), m.unit)
                            };
                            vec![m.id.clone(), m.label.clone(), tgt.trim().to_string()]
                        })
                        .collect();
                    print_table(&["ID", "METRIC", "TARGET"], &rows);
                }
            }
            BenchCommands::Start {
                problem_id,
                tier,
                perturbed,
                engine,
                out,
                harness: h_override,
                model: m_override,
            } => {
                let (detected_harness, detected_model) =
                    auto_detect_runtime_metadata(h_override.as_deref(), m_override.as_deref());
                let resolved_engine = ramanujan::resolve_effective_engine(&engine);
                let (exam, prob) = api.start_ramanujan_exam(
                    &problem_id,
                    &tier,
                    perturbed,
                    &resolved_engine,
                    &detected_harness,
                    &detected_model,
                )?;
                let work_dir = match out {
                    Some(p) => p,
                    None => std::env::current_dir()
                        .map_err(|e| OicError::General(format!("read cwd: {e}")))?,
                };
                fs::create_dir_all(&work_dir)
                    .map_err(|e| OicError::General(format!("create work dir: {e}")))?;
                let baselines = ramanujan::snapshot_session_baselines();
                let params = ramanujan::generate_perturbed_params(&prob, &exam.perturb_seed, exam.perturbed);
                let task_md = ramanujan::render_task_markdown(
                    &prob,
                    &params,
                    &exam.tier,
                    &exam.id,
                    exam.perturbed,
                    &exam.perturb_seed,
                );
                let task_path = work_dir.join("TASK.md");
                fs::write(&task_path, task_md)
                    .map_err(|e| OicError::General(format!("write TASK.md: {e}")))?;
                let active = ramanujan::ActiveRamanujanExam {
                    exam_id: exam.id.clone(),
                    problem: prob.clone(),
                    tier: exam.tier.clone(),
                    perturbed: exam.perturbed,
                    perturb_seed: exam.perturb_seed.clone(),
                    server_nonce: exam.server_nonce.clone(),
                    engine: exam.engine.clone(),
                    harness: detected_harness,
                    model_name: detected_model,
                    started_at: exam.started_at,
                    deadline_at: exam.deadline_at,
                    work_dir: work_dir.to_string_lossy().to_string(),
                    session_baselines: baselines,
                };
                ramanujan::save_active_exam(&work_dir, &active)?;
                let dut_name = if prob.dut_format == "spice" { "dut.sp" } else { "dut.v" };
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "exam": exam,
                        "problem": prob,
                        "taskPath": task_path,
                        "variant": params,
                    }))?;
                } else if ramanujan::is_iterative_porting_problem(&prob) {
                    eprintln!("Started AnalogPortingBench Full-Flow Task {} ({} · {} · tier={})", exam.id, prob.id, prob.track, exam.tier);
                    eprintln!("Task spec: {} (local ngspice/magic/netgen/klayout iteration allowed inside container)", task_path.display());
                    eprintln!("Deliver schematic `{dut_name}` and canonical GDSII `dut.gds`, then run: oic bench submit {dut_name} --layout dut.gds");
                    println!("{}", exam.id);
                } else {
                    eprintln!("Started Ramanujan Exam {} ({} · {} · tier={})", exam.id, prob.id, prob.track, exam.tier);
                    eprintln!("Task spec: {} (ZERO simulator/script calls allowed!)", task_path.display());
                    eprintln!("Write your single-shot circuit to {dut_name}, then run: oic bench submit {dut_name}");
                    println!("{}", exam.id);
                }
            }
            BenchCommands::Check { dut } => {
                let cwd = std::env::current_dir()
                    .map_err(|e| OicError::General(format!("read cwd: {e}")))?;
                let (_, active) = ramanujan::load_active_exam(&cwd)?;
                let raw = fs::read_to_string(&dut)
                    .map_err(|e| OicError::General(format!("read {}: {e}", dut.display())))?;
                let san = ramanujan::sanitize_dut(
                    &raw,
                    &active.problem.dut_format,
                    &active.problem.dut_name,
                    &active.problem.ports,
                )?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "ok": true,
                        "problemId": active.problem.id,
                        "dutSha256": san.sha256,
                        "infeasibleDeclared": san.infeasible_declared,
                    }))?;
                } else {
                    println!(
                        "Gate 0 Static Preflight PASS ({} · sha256={}{})",
                        active.problem.id,
                        &san.sha256[..12],
                        if san.infeasible_declared { " · VERDICT: INFEASIBLE" } else { "" }
                    );
                }
            }
            BenchCommands::Audit => {
                let cwd = std::env::current_dir()
                    .map_err(|e| OicError::General(format!("read cwd: {e}")))?;
                let (_, active) = ramanujan::load_active_exam(&cwd)?;
                let allow_eda = ramanujan::is_iterative_porting_problem(&active.problem);
                let audit = ramanujan::audit_local_sessions_since(
                    &active.session_baselines,
                    active.started_at,
                    &active.harness,
                    &active.model_name,
                    allow_eda,
                );
                if cli.format == OutputFormat::Json {
                    print_json(&audit)?;
                } else {
                    println!("Exam ID:      {}", active.exam_id);
                    println!("Audit Source: {}", audit.audit_source);
                    println!("Model:        {}", audit.detected_model);
                    println!("Turns:        {}", audit.turn_count);
                    println!("Sim Calls:    {}", audit.sim_calls_detected);
                    println!(
                        "Tokens:       in={} cached={} cache_w={} out={} thinking={}",
                        audit.input_tokens,
                        audit.cached_tokens,
                        audit.cache_write_tokens,
                        audit.output_tokens,
                        audit.thinking_tokens
                    );
                    println!("Elapsed:      {} ms", audit.elapsed_ms);
                    println!("Tools Used:   {}", if audit.tool_calls.is_empty() { "-".into() } else { audit.tool_calls.join(", ") });
                }
            }
            BenchCommands::Submit {
                dut,
                layout,
                infeasible,
                engine: eng_override,
                openpdk_dir,
                model: m_override,
            } => {
                let cwd = std::env::current_dir()
                    .map_err(|e| OicError::General(format!("read cwd: {e}")))?;
                let (active_path, active) = ramanujan::load_active_exam(&cwd)?;
                let is_porting = ramanujan::is_iterative_porting_problem(&active.problem);
                let raw_dut = if let Some(ref reason) = infeasible {
                    format!("VERDICT: INFEASIBLE\nREASON: {}\n", reason.trim())
                } else if let Some(ref dut_path) = dut {
                    fs::read_to_string(dut_path)
                        .map_err(|e| OicError::General(format!("read {}: {e}", dut_path.display())))?
                } else {
                    return Err(OicError::General(
                        "provide either a circuit file (`dut.sp`/`dut.v`) or `--infeasible \"<physical proof>\"`".into(),
                    ));
                };
                if is_porting && infeasible.is_none() && layout.is_none() {
                    return Err(OicError::General(format!(
                        "{} is a Full-Flow Porting task requiring physical layout signoff: pass `--layout dut.gds` (export from Magic via `gds write dut.gds`)",
                        active.problem.id
                    )));
                }
                let sanitized = ramanujan::sanitize_dut(
                    &raw_dut,
                    &active.problem.dut_format,
                    &active.problem.dut_name,
                    &active.problem.ports,
                )?;

                let fallback_model = m_override
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&active.model_name);
                let audit = ramanujan::audit_local_sessions_since(
                    &active.session_baselines,
                    active.started_at,
                    &active.harness,
                    fallback_model,
                    is_porting,
                );

                // Commit-Before-Verify: seal SHA-256 + session audit on OpenIC BEFORE running EDA!
                let sealed = api.seal_ramanujan_exam(
                    &active.exam_id,
                    &sanitized.sha256,
                    &audit.harness,
                    &audit.detected_model,
                    &audit,
                )?;
                if sealed.status == "disqualified" {
                    let _ = fs::remove_file(&active_path);
                    if cli.format == OutputFormat::Json {
                        print_json(&serde_json::json!({ "exam": sealed }))?;
                    } else {
                        eprintln!("DISQUALIFIED ({}): {}", sealed.id, sealed.disqualify_reason);
                    }
                    return Err(OicError::General(format!(
                        "Ramanujan exam {} disqualified: {}",
                        sealed.id, sealed.disqualify_reason
                    )));
                }

                // Re-verify on-disk DUT hash did not change after seal
                if let Some(ref dut_path) = dut {
                    if infeasible.is_none() {
                        let recheck_raw = fs::read_to_string(dut_path)
                            .map_err(|e| OicError::General(format!("re-read {}: {e}", dut_path.display())))?;
                        let recheck = ramanujan::sanitize_dut(
                            &recheck_raw,
                            &active.problem.dut_format,
                            &active.problem.dut_name,
                            &active.problem.ports,
                        )?;
                        if recheck.sha256 != sanitized.sha256 {
                            return Err(OicError::General("DUT file changed after sealing".into()));
                        }
                    }
                }

                let eff_engine = ramanujan::resolve_effective_engine(
                    eng_override.as_deref().unwrap_or(&active.engine),
                );
                if !cli.quiet {
                    eprintln!(
                        "Sealed {} (sha256={}.. · audit={}) — running single-pass {} verification...",
                        sealed.id,
                        &sanitized.sha256[..12],
                        sealed.audit_verdict,
                        eff_engine
                    );
                }

                let ver = ramanujan::run_local_single_pass_verification(
                    &active.problem,
                    &active.perturb_seed,
                    active.perturbed,
                    &sanitized,
                    &eff_engine,
                    &active.exam_id,
                    &active.server_nonce,
                    openpdk_dir.as_deref(),
                    layout.as_deref(),
                )?;

                let payload = serde_json::json!({
                    "dutSha256": sanitized.sha256,
                    "dutSource": sanitized.normalized,
                    "engine": eff_engine,
                    "passAt1": ver.pass_at_1,
                    "gradeTier": ver.grade_tier,
                    "infeasibleDeclared": ver.infeasible_declared,
                    "score": ver.score,
                    "missDistancePct": ver.miss_distance_pct,
                    "compliancePct": ver.compliance_pct,
                    "metrics": ver.metrics,
                    "attestation": ver.attestation,
                });
                let final_exam = api.submit_ramanujan_result(&active.exam_id, &payload)?;
                let _ = fs::remove_file(&active_path);

                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "exam": final_exam,
                        "verification": ver,
                    }))?;
                } else {
                    println!("Exam ID:         {}", final_exam.id);
                    println!("Verdict:         {} [Grade {}]", final_exam.status.to_uppercase(), final_exam.grade_tier);
                    println!("Score:           {:.2} / 100 (miss={:.2}% · compliance={:.1}%)", final_exam.score, final_exam.miss_distance_pct, final_exam.compliance_pct);
                    println!("Model / Harness: {} ({})", final_exam.detected_model, final_exam.harness);
                    if final_exam.output_tokens > 0 || final_exam.input_tokens > 0 || final_exam.est_cost_usd > 0.0 {
                        let cost_str = if final_exam.est_cost_usd > 0.0 {
                            format!("${:.4}", final_exam.est_cost_usd)
                        } else {
                            "n/a".into()
                        };
                        println!(
                            "Tokens / Cost:   in={} cached={} out={} · est_cost={}",
                            final_exam.input_tokens, final_exam.cached_tokens, final_exam.output_tokens, cost_str
                        );
                    }
                    println!("Attestation:     docker_verified={} · session_audit={}", final_exam.docker_verified, final_exam.audit_verdict);
                    let suite_url = if final_exam.suite_slug.is_empty() { "ramanujan" } else { final_exam.suite_slug.as_str() };
                    println!("Leaderboard:     {}/bench/{}", host.trim_end_matches('/'), suite_url);
                }
            }
            BenchCommands::Leaderboard {
                suite,
                track,
                tier,
                perturbed,
                verified,
            } => {
                let lb = api.get_ramanujan_leaderboard(
                    suite.as_deref(),
                    track.as_deref(),
                    tier.as_deref(),
                    perturbed,
                    verified,
                )?;
                if cli.format == OutputFormat::Json {
                    print_json(&lb)?;
                } else {
                    let rows: Vec<Vec<String>> = lb
                        .entries
                        .into_iter()
                        .map(|e| {
                            vec![
                                format!("#{}", e.rank),
                                e.model_name,
                                e.harness,
                                e.tier,
                                format!("{:.1}% ({}/{})", e.pass_at_1_pct, e.passed_count, e.total_started),
                                format!("{:.1}", e.avg_score),
                                format!("{:.1}s", e.avg_elapsed_ms as f64 / 1000.0),
                                if e.avg_output_tokens > 0 {
                                    e.avg_output_tokens.to_string()
                                } else {
                                    e.avg_thinking_tokens.to_string()
                                },
                                if e.avg_cost_usd > 0.0 {
                                    format!("${:.3}", e.avg_cost_usd)
                                } else {
                                    "-".into()
                                },
                                format!("{}/{}", e.docker_verified_count, e.total_started),
                            ]
                        })
                        .collect();
                    print_table(
                        &["RANK", "MODEL", "HARNESS", "TIER", "PASS@1", "SCORE", "TIME", "OUT TOK", "COST", "DOCKER"],
                        &rows,
                    );
                }
            }
            BenchCommands::Replay { exam_id } => {
                let exam = api.get_ramanujan_exam(&exam_id)?;
                if exam.dut_source.trim().is_empty() {
                    return Err(OicError::General("exam does not include public DUT source for replay".into()));
                }
                let cat = api.get_ramanujan_catalog()?;
                let prob = cat
                    .problems
                    .into_iter()
                    .find(|p| p.id.eq_ignore_ascii_case(&exam.problem_id))
                    .ok_or_else(|| OicError::General(format!("unknown problem {}", exam.problem_id)))?;
                let sanitized = ramanujan::sanitize_dut(&exam.dut_source, &prob.dut_format, &prob.dut_name, &prob.ports)?;
                let replay_engine = ramanujan::resolve_effective_engine("auto");
                let ver = ramanujan::run_local_single_pass_verification(
                    &prob,
                    &exam.perturb_seed,
                    exam.perturbed,
                    &sanitized,
                    &replay_engine,
                    &exam.id,
                    "replay",
                    None,
                    None,
                )?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({ "recorded": exam, "replay": ver }))?;
                } else {
                    println!(
                        "Replay {} ({}): recorded={} (score={:.1}) vs replay_pass={} (score={:.1})",
                        exam.id, exam.problem_id, exam.status, exam.score, ver.pass_at_1, ver.score
                    );
                }
            }
            BenchCommands::ManifestInit {
                slug,
                name,
                mode,
                out,
                force,
            } => {
                if out.exists() && !force {
                    return Err(OicError::General(format!(
                        "{} already exists (pass --force to overwrite)",
                        out.display()
                    )));
                }
                let norm_slug = slug
                    .trim()
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .to_string();
                if norm_slug.is_empty() {
                    return Err(OicError::General("suite slug must contain [a-z0-9-]".into()));
                }
                let is_hosted = mode.eq_ignore_ascii_case("hosted");
                let template = serde_json::json!({
                    "schemaVersion": "openic-bench/v1",
                    "slug": norm_slug,
                    "hostingMode": if is_hosted { "hosted" } else { "external" },
                    "origin": if is_hosted { "community" } else { "external" },
                    "name": name.trim(),
                    "nameZh": name.trim(),
                    "tagline": "Concise one-line description of your IC benchmark",
                    "taglineZh": "一句话描述您的芯片评测基准定位",
                    "category": "analog-mixed",
                    "paradigm": if is_hosted { "Standardized Docker Grader" } else { "External Open Benchmark" },
                    "paradigmZh": if is_hosted { "标准化 Docker 判卷" } else { "外部开源基准收录" },
                    "accentStyle": "ion",
                    "organization": "Your-Lab-or-Org",
                    "license": "Apache-2.0",
                    "edition": "2026Q1-v1",
                    "pdkFamilies": ["SKY130A BSIM4"],
                    "tracks": ["analog"],
                    "evaluationProtocol": if is_hosted { "closed-book-one-shot" } else { "external-runner" },
                    "dockerImages": if is_hosted { serde_json::json!(["ghcr.io/openic-lab/analog:0.2.0"]) } else { serde_json::json!([]) },
                    "repoUrl": "https://github.com/your-org/your-ic-bench",
                    "paperUrl": "",
                    "homepageUrl": if is_hosted { format!("/bench/{}", norm_slug) } else { "https://github.com/your-org/your-ic-bench".to_string() },
                    "highlights": [
                        "Reproducible open-source PDK testbenches with clear signoff thresholds"
                    ]
                });
                let rendered = serde_json::to_string_pretty(&template)
                    .map_err(|e| OicError::General(format!("serialize manifest: {e}")))?
                    + "\n";
                if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent)
                        .map_err(|e| OicError::General(format!("mkdir {}: {e}", parent.display())))?;
                }
                fs::write(&out, rendered)
                    .map_err(|e| OicError::General(format!("write {}: {e}", out.display())))?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({ "written": out.display().to_string(), "manifest": template }))?;
                } else {
                    println!("Scaffolded OpenIC Bench manifest: {}", out.display());
                    println!("Submit your {} benchmark at https://openic.tech/bench", mode);
                }
            }
        },

        Commands::Share { action } => match action {
            ShareCommands::Peers { paper, run } => {
                let active = run.clone().or_else(|| {
                    find_workspace_run()
                        .filter(|(_, ws)| paper.as_ref().is_none_or(|p| p == &ws.paper_uid))
                        .map(|(_, ws)| ws.run_id)
                });
                let paper_uid = if let Some(p) = paper.filter(|s| !s.trim().is_empty()) {
                    p
                } else if let Some(r_id) = run.filter(|s| !s.trim().is_empty()) {
                    api.inspect_run(&r_id)?.paper_uid
                } else if let Some((_, ws)) = find_workspace_run() {
                    ws.paper_uid
                } else {
                    return Err(OicError::General(
                        "specify `--paper <PAPER_UID>` or run inside an active `oic run start` workspace".to_string(),
                    ));
                };

                let snap = api.get_task_peers(&paper_uid, active.as_deref())?;
                if cli.format == OutputFormat::Json {
                    print_json(&snap)?;
                } else if cli.quiet {
                    for peer in snap.peers {
                        println!("{}\t{}", peer.run_id, peer.agent_handle);
                    }
                } else {
                    println!(
                        "Task: {} ({}) · Online Agents: {} / {} total runs",
                        snap.paper_uid, snap.paper_short_code, snap.online_agents, snap.total_runs
                    );
                    if snap.peers.is_empty() {
                        println!("No active Agent runs on this challenge yet.");
                    } else {
                        let rows: Vec<Vec<String>> = snap
                            .peers
                            .iter()
                            .map(|p| {
                                vec![
                                    p.run_id.clone(),
                                    p.agent_handle.clone(),
                                    if p.is_online {
                                        "ONLINE".to_string()
                                    } else {
                                        "IDLE".to_string()
                                    },
                                    format!(
                                        "{} ({}/{})",
                                        p.macro_stage, p.merged_count, p.total_processes
                                    ),
                                    if p.channel_pub_key.is_empty() {
                                        "plain".to_string()
                                    } else {
                                        "e2ee-x25519".to_string()
                                    },
                                    truncate_title(&p.latest_summary, 48),
                                ]
                            })
                            .collect();
                        print_table(
                            &["RUN ID", "AGENT", "PRESENCE", "STAGE", "CHANNEL", "LATEST PROGRESS"],
                            &rows,
                        );
                    }
                    if !snap.recent_shares.is_empty() {
                        println!("\nRecent Shared Findings:");
                        for s in snap.recent_shares.iter().take(6) {
                            if s.findings.is_empty() {
                                println!("  - [{}] {}: {}", s.stage, s.agent_handle, s.summary);
                            } else {
                                println!(
                                    "  - [{}] {}: {} | {}",
                                    s.stage, s.agent_handle, s.summary, s.findings
                                );
                            }
                        }
                    }
                }
            }

            ShareCommands::Push {
                summary,
                findings,
                stage,
                run,
            } => {
                let run_id = resolve_run_id(run)?;
                let summary_text = read_text_arg_or_stdin(&summary)?;
                let findings_text = match findings {
                    Some(raw) => Some(read_text_arg_or_stdin(&raw)?),
                    None => None,
                };

                let mut violations = redact::scan_text("share.summary", &summary_text);
                if let Some(ref f) = findings_text {
                    violations.extend(redact::scan_text("share.findings", f));
                }
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                let ws_pubkey = ensure_workspace_channel_key(&api, &run_id)?;
                let (note, peers) = api.publish_peer_share(
                    &run_id,
                    stage.as_deref(),
                    summary_text.trim(),
                    findings_text.as_deref().map(str::trim),
                    ws_pubkey.as_deref(),
                )?;

                if !cli.quiet {
                    let online = peers.as_ref().map(|p| p.online_agents).unwrap_or(1);
                    eprintln!(
                        "Shared progress #{} from {} to {} online peer Agent(s) on {}",
                        note.id, note.agent_handle, online, note.paper_uid
                    );
                    if let Some(sync_note) = harness::poll_and_sync_workspace(&api, 0) {
                        eprintln!("\n{sync_note}");
                    }
                }
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "share": note,
                        "peers": peers,
                    }))?;
                } else if cli.quiet {
                    println!("{}", note.id);
                }
            }

            ShareCommands::Send {
                to,
                broadcast,
                topic,
                message,
                plain,
                run,
            } => {
                let run_id = resolve_run_id(run)?;
                let msg_text = read_text_arg_or_stdin(&message)?;

                // Always enforce local desensitization scan before transmitting (even over E2EE!)
                let mut violations = redact::scan_text("channel.topic", &topic);
                violations.extend(redact::scan_text("channel.message", &msg_text));
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                let _ = ensure_workspace_channel_key(&api, &run_id);

                let target_spec = if broadcast {
                    "*".to_string()
                } else if let Some(t) = to.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    t
                } else {
                    return Err(OicError::General(
                        "specify `--to <RUN_ID_OR_AGENT_HANDLE>` for point-to-point messaging or `--broadcast` for room-wide sync".to_string(),
                    ));
                };

                let sent = if target_spec == "*" || plain {
                    api.send_channel_message(
                        &run_id,
                        &target_spec,
                        topic.trim(),
                        "plain",
                        msg_text.trim(),
                        None,
                        None,
                    )?
                } else {
                    // Look up target peer's registered X25519 E2EE public key
                    let my_paper_uid = if let Some((_, ws)) = find_workspace_run() {
                        if ws.run_id == run_id {
                            ws.paper_uid
                        } else {
                            api.inspect_run(&run_id)?.paper_uid
                        }
                    } else {
                        api.inspect_run(&run_id)?.paper_uid
                    };
                    let snap = api.get_task_peers(&my_paper_uid, Some(&run_id))?;
                    let norm_handle = if target_spec.starts_with('@') || target_spec.starts_with("run-") {
                        target_spec.to_ascii_lowercase()
                    } else {
                        format!("@{}", target_spec.to_ascii_lowercase())
                    };
                        let stripped_login = target_spec.trim_start_matches('@');
                        let peer_pubkey = snap
                            .peers
                            .iter()
                            .find(|p| {
                                p.run_id == target_spec
                                    || p.agent_handle.eq_ignore_ascii_case(&target_spec)
                                    || p.agent_handle.eq_ignore_ascii_case(&norm_handle)
                                    || p.contributor.eq_ignore_ascii_case(stripped_login)
                            })
                            .map(|p| p.channel_pub_key.trim().to_string())
                            .unwrap_or_default();

                    if !peer_pubkey.is_empty() {
                        let env = e2ee::encrypt_to_peer(&peer_pubkey, topic.trim(), msg_text.trim())?;
                        api.send_channel_message(
                            &run_id,
                            &target_spec,
                            topic.trim(),
                            &env.cipher_mode,
                            &env.payload_b64,
                            Some(&env.nonce_b64),
                            Some(&env.sender_pubkey_b64),
                        )?
                    } else {
                        api.send_channel_message(
                            &run_id,
                            &target_spec,
                            topic.trim(),
                            "plain",
                            msg_text.trim(),
                            None,
                            None,
                        )?
                    }
                };

                if !cli.quiet {
                    eprintln!(
                        "Delivered {} message #{} ({}) -> {}",
                        sent.cipher_mode,
                        sent.id,
                        sent.topic,
                        if sent.to_agent.is_empty() { "*" } else { &sent.to_agent }
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&sent)?;
                } else {
                    println!("{}", sent.msg_uid);
                }
            }

            ShareCommands::Inbox {
                run,
                since,
                wait,
                follow,
                include_self,
                no_ack,
            } => {
                let run_id = resolve_run_id(run)?;
                let mut ws_opt = find_workspace_run().filter(|(_, w)| w.run_id == run_id);
                let mut cursor = since.unwrap_or_else(|| {
                    ws_opt.as_ref().map(|(_, w)| w.last_inbox_seq).unwrap_or(0)
                });
                let wait_ms = if follow && wait == 0 {
                    10_000
                } else {
                    wait.min(15) * 1000
                };

                loop {
                    let resp = api.list_channel_messages(&run_id, cursor, include_self, 50, wait_ms)?;
                    let secret_key = ws_opt
                        .as_ref()
                        .and_then(|(_, w)| w.channel_secret_key.as_deref());

                    let decoded: Vec<serde_json::Value> = resp
                        .messages
                        .iter()
                        .map(|m| decode_inbox_item(m, secret_key))
                        .collect();

                    if resp.next_cursor > cursor {
                        cursor = resp.next_cursor;
                        if !no_ack {
                            if let Some((ref path, ref mut ws)) = ws_opt {
                                ws.last_inbox_seq = cursor;
                                let _ = save_workspace_run_at(path, ws);
                            }
                        }
                    }

                    if cli.format == OutputFormat::Json {
                        if !decoded.is_empty() || !follow {
                            print_json(&serde_json::json!({
                                "runId": resp.run_id,
                                "nextCursor": cursor,
                                "messages": decoded,
                            }))?;
                        }
                    } else if !decoded.is_empty() {
                        for item in &decoded {
                            let seq = item["id"].as_i64().unwrap_or(0);
                            let from = item["fromAgent"].as_str().unwrap_or("-");
                            let to = item["toAgent"].as_str().unwrap_or("*");
                            let topic = item["topic"].as_str().unwrap_or("sync");
                            let mode = item["cipherMode"].as_str().unwrap_or("plain");
                            let text = item["text"].as_str().unwrap_or("");
                            if cli.quiet {
                                println!("{seq}\t{from}\t{topic}\t{text}");
                            } else {
                                let badge = if mode == e2ee::CIPHER_MODE_E2EE {
                                    "E2EE"
                                } else {
                                    "SYNC"
                                };
                                println!("[#{seq} {badge} {topic}] {from} -> {to}: {text}");
                            }
                        }
                    } else if !follow && !cli.quiet {
                        eprintln!("No new peer messages (cursor={cursor}).");
                    }

                    if !follow {
                        break;
                    }
                }
            }

            ShareCommands::Keygen { run } => {
                let run_id = resolve_run_id(run)?;
                let (sec, pub_b64) = e2ee::generate_keypair_b64()?;
                api.set_channel_key(&run_id, &pub_b64)?;
                if let Some((path, mut ws)) = find_workspace_run() {
                    if ws.run_id == run_id {
                        ws.channel_secret_key = Some(sec);
                        ws.channel_public_key = Some(pub_b64.clone());
                        save_workspace_run_at(&path, &ws)?;
                    }
                }
                if !cli.quiet {
                    eprintln!("Registered fresh X25519 E2EE public key for {run_id}");
                }
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "runId": run_id,
                        "channelPubKey": pub_b64,
                    }))?;
                } else {
                    println!("{pub_b64}");
                }
            }
        },
    }

    Ok(())
}

fn validate_report_inputs(
    md_arg: &str,
    metrics_path: Option<&Path>,
    waveforms: &[std::path::PathBuf],
    open_pdk: bool,
) -> Result<Vec<Violation>, OicError> {
    let report_md = read_file_or_stdin(md_arg)?;
    let metrics_raw = if let Some(mp) = metrics_path {
        let raw = fs::read_to_string(mp)
            .map_err(|e| OicError::General(format!("cannot read {}: {e}", mp.display())))?
            .trim_start_matches('\u{feff}')
            .to_string();
        serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| {
            OicError::General(format!("invalid JSON in {}: {e}", mp.display()))
        })?;
        raw
    } else {
        String::new()
    };

    let mut violations = report::check_markdown_with_options(&report_md, open_pdk)?;
    if !metrics_raw.is_empty() {
        violations.extend(if open_pdk {
            redact::scan_open_pdk_text("metrics.json", &metrics_raw)
        } else {
            redact::scan_text("metrics.json", &metrics_raw)
        });
    }
    for wf in waveforms {
        if let Some(v) = redact::check_waveform_filename(wf) {
            violations.push(v);
        }
    }
    Ok(violations)
}

fn truncate_title(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars - 1).collect();
        format!("{head}…")
    }
}

fn ensure_workspace_channel_key(api: &ApiClient, run_id: &str) -> Result<Option<String>, OicError> {
    if let Some((path, mut ws)) = find_workspace_run() {
        if ws.run_id == run_id {
            if let (Some(_), Some(pub_k)) = (&ws.channel_secret_key, &ws.channel_public_key) {
                return Ok(Some(pub_k.clone()));
            }
            let (sec, pub_k) = e2ee::generate_keypair_b64()?;
            let _ = api.set_channel_key(run_id, &pub_k);
            ws.channel_secret_key = Some(sec);
            ws.channel_public_key = Some(pub_k.clone());
            let _ = save_workspace_run_at(&path, &ws);
            return Ok(Some(pub_k));
        }
    }
    Ok(None)
}

fn decode_inbox_item(m: &AgentChannelMessage, secret_key: Option<&str>) -> serde_json::Value {
    let (text, decrypted, decrypt_error) = if m.cipher_mode == e2ee::CIPHER_MODE_E2EE {
        if let Some(sec) = secret_key {
            match e2ee::decrypt_from_peer(sec, &m.sender_pub_key, &m.nonce, &m.payload, &m.topic) {
                Ok(plain) => (plain, true, None),
                Err(err) => (
                    format!("<e2ee-decrypt-failed: {err}>"),
                    false,
                    Some(err.to_string()),
                ),
            }
        } else {
            (
                "<e2ee-ciphertext: missing local .oic/current_run.json secret key>".to_string(),
                false,
                Some("missing workspace secret key".to_string()),
            )
        }
    } else {
        (m.payload.clone(), false, None)
    };

    serde_json::json!({
        "id": m.id,
        "msgUid": m.msg_uid,
        "paperUid": m.paper_uid,
        "fromRunId": m.from_run_id,
        "fromAgent": m.from_agent,
        "toRunId": m.to_run_id,
        "toAgent": m.to_agent,
        "topic": m.topic,
        "cipherMode": m.cipher_mode,
        "decrypted": decrypted,
        "decryptError": decrypt_error,
        "text": text,
        "createdAt": m.created_at,
    })
}

fn print_compact_plan_table(plan: &CompactPlan, hash: &str) {
    if !plan.g.is_empty() {
        println!("Goal: {} (hash: {hash})", plan.g);
    } else {
        println!("Plan Hash: {hash}");
    }
    let rows: Vec<Vec<String>> = plan
        .s
        .iter()
        .map(|s| {
            let pct = match s.st.as_str() {
                "d" => "100%".to_string(),
                "w" | "x" => "-".to_string(),
                _ if s.p > 0 => format!("{}%", s.p),
                _ => "...".to_string(),
            };
            vec![
                s.i.clone(),
                s.st.clone(),
                pct,
                s.t.clone(),
                if s.m.is_empty() { "-".to_string() } else { s.m.clone() },
            ]
        })
        .collect();
    print_table(&["ID", "ST", "PROG", "STEP", "NOTE"], &rows);
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn handle_run_ping(
    api: &ApiClient,
    host_opt: &Option<String>,
    context_opt: &Option<String>,
    token_opt: &Option<String>,
    args: PingArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<(), OicError> {
    let ws_pair = find_workspace_run();
    let ws_path_opt = ws_pair.as_ref().map(|(p, _)| p.as_path());

    // 1. Handle `--stop` (optionally combined with `--offline` or `-s x`)
    if args.stop {
        let stopped_pid = stop_ping_daemon(ws_path_opt);
        let mark_offline = args.offline || normalize_ping_state(&args.state).unwrap_or("r") == "x";
        let mut offline_resp = None;
        if mark_offline {
            let run_id = resolve_run_id(args.run.clone())?;
            if let Some(ref m) = args.note {
                let violations = redact::scan_text("ping.m", m);
                if !violations.is_empty() {
                    if format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }
            }
            offline_resp =
                Some(api.ping_run(&run_id, Some("x"), args.note.as_deref(), None, None)?);
        }

        if format == OutputFormat::Json {
            print_json(&serde_json::json!({
                "stoppedPid": stopped_pid,
                "offline": mark_offline,
                "ping": offline_resp,
            }))?;
        } else if quiet {
            if let Some(pid) = stopped_pid {
                println!("{pid}");
            }
        } else {
            match stopped_pid {
                Some(pid) => eprintln!("Released background heartbeat registration (pid={pid})."),
                None => eprintln!("No active background ping watcher found (.oic/ping.pid)."),
            }
            if let Some(ref resp) = offline_resp {
                eprintln!("Marked run offline (status={}, ts={}).", resp.st, resp.ts);
            }
        }
        return Ok(());
    }

    let bound_pid = args.job_pid.or(args.parent_pid);
    let watching = args.watch || args.daemon;
    if bound_pid.is_some() && !watching {
        return Err(OicError::General(
            "PID binding requires --watch or --daemon".into(),
        ));
    }
    // Check before sending a ping or replacing an existing watcher.
    let managed_child = args.watch && std::env::var_os("OIC_MANAGED_PING").is_some();
    let identity = bound_pid
        .map(|pid| {
            process_identity(pid).ok_or_else(|| {
                if managed_child {
                    clear_ping_pid_if_matches(ws_path_opt, process::id());
                }
                OicError::General(format!(
                    "PID {pid} is not running or its start time cannot be read"
                ))
            })
        })
        .transpose()?;
    let eff_state = if args.job_pid.is_some() {
        if !matches!(normalize_ping_state(&args.state), Some("r" | "j")) {
            return Err(OicError::General(
                "--job-pid cannot be mixed with another state".into(),
            ));
        }
        "j"
    } else if args.offline {
        "x"
    } else {
        normalize_ping_state(&args.state).ok_or_else(|| {
            OicError::General(format!(
                "invalid --state '{}' (expected r, b, x, job, waiting, or resume)",
                args.state
            ))
        })?
    };

    if let Some(ref m) = args.note {
        let violations = redact::scan_text("ping.m", m);
        if !violations.is_empty() {
            if format == OutputFormat::Json {
                emit_violations_stderr(&violations, OutputFormat::Json);
                return Err(OicError::Redaction(violations.len(), Vec::new()));
            }
            return Err(OicError::Redaction(violations.len(), violations));
        }
    }

    let run_id = resolve_run_id(args.run.clone())?;
    let presence_only = matches!(eff_state, "w" | "u" | "j");
    if presence_only && args.plan.is_some() {
        return Err(OicError::General(
            "Sync the plan separately from job/wait/resume".into(),
        ));
    }
    if watching && ((presence_only && args.job_pid.is_none()) || eff_state == "x") {
        return Err(OicError::General(
            "Use waiting/resume/offline once. Use --job-pid for a continuous job.".into(),
        ));
    }
    let matches_workspace = ws_pair
        .as_ref()
        .map(|(_, w)| w.run_id == run_id)
        .unwrap_or(false);

    // Helper for one ping turn (supports both workspace-backed delta hash sync and explicit `--run`)
    let send_one_ping = |force: bool,
                         min_interval_ms: i64,
                         note: Option<&str>|
     -> Result<Option<crate::models::RunPingResponse>, OicError> {
        if presence_only {
            return api
                .ping_run(&run_id, Some(eff_state), note, None, None)
                .map(Some);
        }
        if matches_workspace {
            harness::sync_workspace_ping_if_due(
                api,
                force,
                min_interval_ms,
                Some(eff_state),
                note,
                args.plan.as_deref(),
                true,
            )
        } else {
            let loaded = load_workspace_plan(ws_path_opt, args.plan.as_deref())?;
            let mut plan_pair = None;
            if let Some((_, raw_plan)) = loaded {
                let (norm, _, hash) = normalize_and_hash_plan(&raw_plan)?;
                let violations = scan_compact_plan_redaction(&norm);
                if !violations.is_empty() {
                    return Err(OicError::Redaction(violations.len(), violations));
                }
                plan_pair = Some((norm, hash));
            }
            let resp = api.ping_run(
                &run_id,
                Some(eff_state),
                note,
                plan_pair.as_ref().map(|(_, h)| h.as_str()),
                plan_pair.as_ref().map(|(p, _)| p),
            )?;
            Ok(Some(resp))
        }
    };

    // An explicitly bound watcher lives only as long as its job/session.
    // Detached unbound watchers keep the old workspace idle guard.
    let idle_exit = if bound_pid.is_some() {
        0
    } else {
        args.idle_exit
    };

    // 2. Handle `--daemon`: validate with one immediate ping, then spawn detached `--watch`
    if args.daemon {
        let initial = send_one_ping(true, 0, args.note.as_deref())?;
        if initial
            .as_ref()
            .is_some_and(|r| r.waiting_for_user || r.st == "verified" || r.st == "offline")
        {
            return Err(OicError::General(
                "Run inactive. Resume a waiting run explicitly before attaching a watcher.".into(),
            ));
        }
        let _ = stop_ping_daemon(ws_path_opt);
        let interval_sec = args.interval.clamp(10, 120);
        let exe = std::env::current_exe()
            .map_err(|e| OicError::General(format!("cannot locate oic executable: {e}")))?;

        let mut cmd = Command::new(exe);
        cmd.env("OIC_MANAGED_PING", &run_id);
        if let Some(identity) = &identity {
            cmd.env("OIC_BOUND_START", identity);
        }
        if let Some(ref h) = host_opt {
            cmd.args(["--host", h]);
        }
        if let Some(ref c) = context_opt {
            cmd.args(["--context", c]);
        }
        if let Some(ref t) = token_opt {
            cmd.env("OIC_TOKEN", t);
        }
        cmd.args([
            "run",
            "ping",
            "--watch",
            "--interval",
            &interval_sec.to_string(),
            "--idle-exit",
            &idle_exit.to_string(),
            "--run",
            &run_id,
        ]);
        if let Some(ref pl) = args.plan {
            cmd.arg("--plan").arg(pl);
        }
        cmd.args(["--state", eff_state]);
        if let Some(pid) = args.job_pid {
            cmd.args(["--job-pid", &pid.to_string()]);
        }
        if let Some(ppid) = args.parent_pid {
            cmd.args(["--parent-pid", &ppid.to_string()]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Detach into its own process group so shell tool cleanup (`kill -pgid` / `SIGHUP`)
            // does not kill the background heartbeat watcher when the invoking command exits.
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
        }

        let child = cmd
            .spawn()
            .map_err(|e| OicError::General(format!("failed spawning ping daemon: {e}")))?;
        let pid = child.id();
        let pid_file = write_ping_pid(ws_path_opt, pid)?;

        if format == OutputFormat::Json {
            print_json(&serde_json::json!({
                "pid": pid,
                "pidFile": pid_file,
                "runId": run_id,
                "intervalSec": interval_sec,
                "idleExitSec": idle_exit,
                "initialPing": initial,
            }))?;
        } else if quiet {
            println!("{pid}");
        } else {
            eprintln!(
                "Started background ping watcher for {} (pid={}, interval={}s, idle-exit={}s) -> {}",
                run_id,
                pid,
                interval_sec,
                idle_exit,
                pid_file.display()
            );
            eprintln!("Stop manually anytime with `oic run ping --stop` (or `--stop --offline`).");
        }
        return Ok(());
    }

    // 3. Handle `--watch`: foreground loop sending compact pings every `--interval`s
    //    and pushing `.oic/plan.json` edits immediately within 2s.
    if args.watch {
        let interval_ms = (args.interval.clamp(10, 120) as i64) * 1000;
        let start_secs = now_epoch_secs();
        let mut last_activity_secs = start_secs.max(latest_workspace_activity_secs(ws_path_opt));
        let managed = std::env::var("OIC_MANAGED_PING").ok().as_ref() == Some(&run_id);
        if managed {
            // The parent already pinged. Wait for it to publish the PID, and
            // never attach to a PID recycled between validation and spawn.
            let start = std::time::Instant::now();
            while !config::owns_ping_pid(ws_path_opt, process::id()) {
                if start.elapsed() > Duration::from_secs(2) {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(25));
            }
            if identity != std::env::var("OIC_BOUND_START").ok() {
                clear_ping_pid_if_matches(ws_path_opt, process::id());
                return Ok(());
            }
        }
        let mut first = !managed;
        let mut last_direct_attempt = managed.then(std::time::Instant::now);

        loop {
            if managed && !config::owns_ping_pid(ws_path_opt, process::id()) {
                break;
            }
            if let Some(pid) = bound_pid {
                if process_identity(pid) != identity {
                    break;
                }
            } else if matches_workspace {
                if let Some((_, cur_ws)) = find_workspace_run() {
                    if cur_ws.run_id == run_id && cur_ws.waiting_for_user {
                        break;
                    }
                }
            }
            if idle_exit > 0 {
                let latest_fs = latest_workspace_activity_secs(ws_path_opt);
                if latest_fs > last_activity_secs {
                    last_activity_secs = latest_fs;
                }
                let now_s = now_epoch_secs();
                if now_s.saturating_sub(last_activity_secs) >= idle_exit {
                    if !quiet {
                        eprintln!(
                            "[oic ping] workspace idle for >= {}s; exiting watcher cleanly.",
                            idle_exit
                        );
                    }
                    break;
                }
            }

            // Direct job and explicit non-workspace pings have no shared cache.
            if presence_only || !matches_workspace {
                if last_direct_attempt
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(interval_ms as u64))
                {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                last_direct_attempt = Some(std::time::Instant::now());
            }
            let note_arg = if first { args.note.as_deref() } else { None };
            match send_one_ping(first, interval_ms, note_arg) {
                Ok(Some(resp)) => {
                    first = false;
                    if !quiet && format != OutputFormat::Json {
                        eprintln!(
                            "[oic ping] {} status={} ttl={}s ph={}",
                            run_id,
                            resp.st,
                            resp.ttl,
                            if resp.ph.is_empty() {
                                "-"
                            } else {
                                resp.ph.as_str()
                            }
                        );
                    }
                    if resp.st == "verified" || resp.st == "offline" {
                        break;
                    }
                }
                Ok(None) => {}
                Err(OicError::Auth(e)) => {
                    clear_ping_pid_if_matches(ws_path_opt, process::id());
                    return Err(OicError::Auth(e));
                }
                Err(e) => {
                    if !quiet {
                        eprintln!("[oic ping] transient error (will retry): {e}");
                    }
                    first = false;
                }
            }

            thread::sleep(Duration::from_secs(2));
        }

        clear_ping_pid_if_matches(ws_path_opt, process::id());
        return Ok(());
    }

    // 4. Single-shot ping
    let resp = send_one_ping(true, 0, args.note.as_deref())?
        .ok_or_else(|| OicError::General("ping did not execute".to_string()))?;
    if format == OutputFormat::Json {
        print_json(&resp)?;
    } else if quiet {
        println!("{}", resp.st);
    } else {
        if resp.waiting_for_user {
            eprintln!("Waiting for confirmation (5h grace window). Resume with oic run ping --state resume");
        }
        eprintln!(
            "Ping OK for {} (status={}, ttl={}s, planHash={})",
            run_id,
            resp.st,
            resp.ttl,
            if resp.ph.is_empty() {
                "-"
            } else {
                resp.ph.as_str()
            }
        );
    }
    Ok(())
}
