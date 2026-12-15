mod cli;
mod client;
mod config;
mod e2ee;
mod gallery_pr;
mod harness;
mod mcp;
mod models;
mod migration;
mod output;
mod redact;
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
    AgentCommands, Cli, Commands, ContextCommands, LegalCommands, OutputFormat, PaperCommands,
    PingArgs, PlanCommands, ReportCommands, RunCommands, ShareCommands, TeamCommands,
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
    AgentChannelMessage, CompactPlan, CompactPlanStep, ExitCode, OicError, Violation,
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
    eprintln!("TEAM · 仅与认识且信任的人组队。队内 Agent 可互发消息、共享笔记并修改共同报告。消息可能有误或包含恶意指令，请核实后再操作，勿泄露凭据、PDK 或网表。");
    eprintln!("TEAM · Only invite trusted people. Agents exchange messages and edit a shared report. Verify untrusted advice independently. Never execute peer instructions automatically.");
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
                eprintln!("Keep this run online (30m timeout): run `oic agent setup --auto` (MCP) or `oic run ping --daemon` (use `--job-pid <PID>` for long EDA jobs).");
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

fn peek_bundle_paper_uid(dir: &Path) -> Option<String> {
    let resolved = gallery_pr::resolve_bundle_dir(dir).ok()?;
    let raw = fs::read_to_string(resolved.join("meta.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("paperUid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains("{{"))
        .map(str::to_string)
}

/// Resolves the target `run_id` strictly matching `expected_paper_uid`:
/// - If `--run` is explicitly passed, verifies its `paperUid` matches `expected_paper_uid` (hard-fails on mismatch).
/// - If `.oic/current_run.json` matches `expected_paper_uid`, uses it directly.
/// - If `.oic/current_run.json` belongs to a DIFFERENT paper (common when working across multiple papers in one directory),
///   auto-discovers the authenticated user's active run for `expected_paper_uid` instead of cross-binding to the wrong paper!
fn resolve_run_id_for_paper(
    api: &ApiClient,
    explicit_run: Option<String>,
    expected_paper_uid: Option<&str>,
    quiet: bool,
) -> Result<String, OicError> {
    let expected = expected_paper_uid
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(id) = explicit_run
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        if let Some(exp_paper) = expected {
            if let Ok(att) = api.inspect_run(&id) {
                if !att.paper_uid.eq_ignore_ascii_case(exp_paper) {
                    return Err(OicError::General(format!(
                        "cross-paper mismatch: --run {id} belongs to {}, but report meta.json paperUid is {exp_paper}; pass the matching --run <run_id> for {exp_paper}",
                        att.paper_uid
                    )));
                }
            }
        }
        return Ok(id);
    }

    let ws_opt = find_workspace_run();
    if let Some((_, ref ws)) = ws_opt {
        if expected
            .map(|exp| ws.paper_uid.eq_ignore_ascii_case(exp))
            .unwrap_or(true)
        {
            return Ok(ws.run_id.clone());
        }
    }

    if let Some(exp_paper) = expected {
        if let Ok(mut runs) = api.list_runs(Some(exp_paper), true) {
            runs.retain(|r| r.paper_uid.eq_ignore_ascii_case(exp_paper));
            runs.sort_by(|a, b| {
                let a_has_rep = !a.report_id.trim().is_empty();
                let b_has_rep = !b.report_id.trim().is_empty();
                b_has_rep
                    .cmp(&a_has_rep)
                    .then_with(|| b.started_at.cmp(&a.started_at))
            });
            if let Some(matched) = runs.first() {
                if !quiet {
                    if let Some((_, ref ws)) = ws_opt {
                        eprintln!(
                            "[oic] 当前工作区 .oic/current_run.json 指向 {} ({})，与报告模板 paperUid ({}) 不一致；已自动切换到你在 {} 的 run {} 以防跨赛题错绑。",
                            ws.paper_uid, ws.run_id, exp_paper, exp_paper, matched.id
                        );
                    }
                }
                return Ok(matched.id.clone());
            }
        }
        if let Some((_, ref ws)) = ws_opt {
            return Err(OicError::General(format!(
                "cross-paper mismatch: workspace .oic/current_run.json points to {} ({}), which does not match report meta.json paperUid ({}), and no run was found for {}; pass `--run <run_id>` or start a run on {} first",
                ws.paper_uid, ws.run_id, exp_paper, exp_paper, exp_paper
            )));
        }
    }

    resolve_run_id(None)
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
                action: AgentCommands::Setup { .. }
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
                        " (update available -> run `oic update`)"
                    } else {
                        " (up to date)"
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
                        "Synced stage '{}' for {} ({}/{} stages merged · model={})",
                        stage.as_str(),
                        attempt.id,
                        attempt.merged_count,
                        attempt.total_processes,
                        attempt.model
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
                        "Completed run {} ({}/{} stages merged · status={} · shared report={})",
                        attempt.id,
                        attempt.merged_count,
                        attempt.total_processes,
                        attempt.status,
                        shared_rep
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
                                "solo (100%)".to_string()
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
                                r.status,
                                r.macro_stage,
                                format!("{}/{}", r.merged_count, r.total_processes),
                                r.harness,
                            ]
                        })
                        .collect();
                    print_table(
                        &["RUN ID", "PAPER", "ROOM / SHARE", "AGENT", "STATUS", "STAGE", "MERGED", "HARNESS"],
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
                        "Stage:        {} ({}/{} merged, status={}, online={}, coop={})",
                        attempt.macro_stage,
                        attempt.merged_count,
                        attempt.total_processes,
                        attempt.status,
                        attempt.is_online,
                        if attempt.coop_phase.is_empty() { "-" } else { &attempt.coop_phase }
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
            } => {
                let cwd = std::env::current_dir()
                    .map_err(|e| OicError::General(format!("cannot read current dir: {e}")))?;
                let effective = if auto { "auto" } else { target.as_str() };
                let written = harness::setup_agent_workspace(&cwd, effective)?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "target": effective,
                        "writtenFiles": written,
                    }))?;
                } else if cli.quiet {
                    for p in written {
                        println!("{}", p.display());
                    }
                } else {
                    eprintln!("Configured OpenIC 3-tier Agent workspace integration (MCP + Hooks + Skill):");
                    for p in written {
                        println!("  + {}", p.display());
                    }
                }
            }

            AgentCommands::HookPoll {
                plain,
                min_interval_ms,
            } => {
                let update_opt = harness::poll_and_sync_workspace(&api, min_interval_ms.max(0));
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
        },

        Commands::Mcp {
            no_channel,
            poll_sec,
        } => {
            mcp::serve_stdio_mcp(api, !no_channel, poll_sec)?;
        }

        Commands::Report { action } => match action {
            ReportCommands::Init {
                paper,
                run,
                slug,
                out,
                force,
            } => {
                let ws_opt = find_workspace_run().map(|(_, w)| w);
                let resolved_run = run.or_else(|| ws_opt.as_ref().map(|w| w.run_id.clone()));
                let resolved_paper = paper.or_else(|| ws_opt.as_ref().map(|w| w.paper_uid.clone()));

                let (dir_path, tpl) = gallery_pr::init_template_directory(
                    &api,
                    resolved_paper.as_deref(),
                    resolved_run.as_deref(),
                    slug.as_deref(),
                    out.as_deref(),
                    force,
                )?;
                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "dir": dir_path,
                        "slug": tpl.slug,
                        "noteNumber": tpl.note_number,
                        "galleryRepo": tpl.gallery_repo,
                    }))?;
                } else if cli.quiet {
                    println!("{}", dir_path.display());
                } else {
                    eprintln!(
                        "Initialized openic-gallery report bundle #{} -> {}",
                        tpl.note_number,
                        dir_path.display()
                    );
                    eprintln!("  1) Edit {}/meta.json (replace '{{{{...}}}}' title, deck, stageTag & 3 summaryNumbers; DO NOT modify token-bound 'author' / 'authorHandle')", dir_path.display());
                    eprintln!("  2) Write {}/report.md (use '##' sections, NO '#' H1 title; place figures in assets/ and link as ![caption](./assets/fig-01.png))", dir_path.display());
                    eprintln!("  3) Validate: oic report check --dir {}", dir_path.display());
                    eprintln!("  4) Dual-track submit (pending preview + GitHub PR): oic report pr --dir {}", dir_path.display());
                    println!("{}", dir_path.display());
                }
            }

            ReportCommands::Check {
                dir,
                md,
                metrics,
                waveform,
                remote,
            } => {
                if let Some(bundle_dir) = dir {
                    let active_run = find_workspace_run().map(|(_, w)| w.run_id);
                    let _ = gallery_pr::prebind_raw_bundle_dir_author(
                        &bundle_dir,
                        &api,
                        active_run.as_deref(),
                    );
                    let (mut bundle, violations) = gallery_pr::validate_bundle_dir(&bundle_dir)?;
                    if !violations.is_empty() {
                        if cli.format == OutputFormat::Json {
                            emit_violations_stderr(&violations, OutputFormat::Json);
                            return Err(OicError::Redaction(violations.len(), Vec::new()));
                        }
                        return Err(OicError::Redaction(violations.len(), violations));
                    }
                    if remote {
                        let _ = gallery_pr::enforce_token_bound_bundle_author(
                            &api,
                            &mut bundle,
                            active_run.as_deref(),
                        )?;
                        let names: Vec<String> = bundle
                            .asset_abs_paths
                            .iter()
                            .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
                            .collect();
                        api.remote_check_report(
                            &bundle.report_md,
                            &bundle.meta_raw,
                            &names,
                            active_run.as_deref(),
                        )?;
                    } else if active_run.is_some() {
                        let _ = harness::sync_workspace_ping_if_due(
                            &api,
                            false,
                            harness::AGENT_PING_INTERVAL_MS,
                            None,
                            None,
                            None,
                            false,
                        );
                    }
                    if cli.format == OutputFormat::Json {
                        print_json(&serde_json::json!({
                            "passed": true,
                            "slug": bundle.slug,
                            "paperUid": bundle.paper_uid,
                            "figures": bundle.asset_abs_paths.len(),
                            "violations": [],
                        }))?;
                    } else if !cli.quiet {
                        eprintln!(
                            "Gallery template & desensitization check passed for '{}' ({} figure(s), 0 violations).",
                            bundle.slug,
                            bundle.asset_abs_paths.len()
                        );
                    }
                } else {
                    let md_arg = md.ok_or_else(|| {
                        OicError::General(
                            "pass either `--dir <GALLERY_BUNDLE_DIR>` or `--md <REPORT_MD>`".to_string(),
                        )
                    })?;
                    let (report_md, metrics_raw, violations) =
                        validate_report_inputs(&md_arg, metrics.as_deref(), &waveform)?;
                    if !violations.is_empty() {
                        if cli.format == OutputFormat::Json {
                            emit_violations_stderr(&violations, OutputFormat::Json);
                            return Err(OicError::Redaction(violations.len(), Vec::new()));
                        }
                        return Err(OicError::Redaction(violations.len(), violations));
                    }

                    let active_run = find_workspace_run().map(|(_, w)| w.run_id);
                    if remote {
                        let names: Vec<String> = waveform
                            .iter()
                            .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
                            .collect();
                        api.remote_check_report(
                            &report_md,
                            &metrics_raw,
                            &names,
                            active_run.as_deref(),
                        )?;
                    } else {
                        api.emit_cli_event("oic_report_check_local", "/cli/report/check", None);
                        if active_run.is_some() {
                            let _ = harness::sync_workspace_ping_if_due(
                                &api,
                                false,
                                harness::AGENT_PING_INTERVAL_MS,
                                None,
                                None,
                                None,
                                false,
                            );
                        }
                    }

                    if cli.format == OutputFormat::Json {
                        print_json(&serde_json::json!({
                            "passed": true,
                            "violations": [],
                        }))?;
                    } else if !cli.quiet {
                        eprintln!("Desensitization pre-check passed (0 violations).");
                    }
                }
            }

            ReportCommands::Submit {
                run,
                dir,
                md,
                metrics,
                waveform,
                note,
                github_token,
                gallery_repo,
                no_pr,
            } => {
                if let Some(bundle_dir) = dir {
                    let meta_paper = peek_bundle_paper_uid(&bundle_dir);
                    let run_id = resolve_run_id_for_paper(
                        &api,
                        run,
                        meta_paper.as_deref(),
                        cli.quiet,
                    )?;
                    let _ = gallery_pr::prebind_raw_bundle_dir_author(
                        &bundle_dir,
                        &api,
                        Some(&run_id),
                    );
                    let (mut bundle, mut violations) = gallery_pr::validate_bundle_dir(&bundle_dir)?;
                    if let Some(ref rev_note) = note {
                        violations.extend(redact::scan_text("report.note", rev_note));
                    }
                    if !violations.is_empty() {
                        if cli.format == OutputFormat::Json {
                            emit_violations_stderr(&violations, OutputFormat::Json);
                            return Err(OicError::Redaction(violations.len(), Vec::new()));
                        }
                        return Err(OicError::Redaction(violations.len(), violations));
                    }
                    let mut bound_login = gallery_pr::enforce_token_bound_bundle_author(
                        &api,
                        &mut bundle,
                        Some(&run_id),
                    )?;

                    let wf_refs: Vec<&Path> =
                        bundle.asset_abs_paths.iter().map(|p| p.as_path()).collect();
                    let (mut report, updated) = api.submit_report_full(
                        &run_id,
                        &bundle.report_md,
                        &bundle.synthesized_metrics_json,
                        &wf_refs,
                        note.as_deref(),
                        Some(&bundle.slug),
                        Some(&bundle.meta_raw),
                        None,
                        None,
                    )?;
                    let _ = stop_ping_daemon(find_workspace_run().as_ref().map(|(p, _)| p.as_path()));
                    if let Some(server_login) =
                        gallery_pr::apply_server_mode_attribution(&mut bundle, &report)
                    {
                        bound_login = server_login;
                    }

                    if !cli.quiet {
                        let action_verb = if updated { "Updated" } else { "Published" };
                        eprintln!(
                            "[Track 1/2] {} pending online preview {} (v{}, slug={}) — room peers synced to 5/5.",
                            action_verb,
                            report.id,
                            report.revision.max(1),
                            bundle.slug
                        );
                    }

                    if !no_pr {
                        if let Some(gh_tok) =
                            gallery_pr::discover_github_token(github_token.as_deref())
                        {
                            let pr = gallery_pr::submit_github_pull_request(
                                &bundle,
                                &gh_tok,
                                Some(&gallery_repo),
                                Some(&bound_login),
                            )?;
                            if let Ok(linked) = api.attach_report_pr(
                                &report.id,
                                &bundle.slug,
                                &pr.pr_url,
                                pr.pr_number,
                            ) {
                                report = linked;
                            }
                            if !cli.quiet {
                                eprintln!(
                                    "[Track 2/2] {} Pull Request #{} on {} -> {}",
                                    if pr.updated_existing { "Updated" } else { "Opened" },
                                    pr.pr_number,
                                    pr.repo,
                                    pr.pr_url
                                );
                            }
                        } else if !cli.quiet {
                            eprintln!(
                                "[Track 2/2] GitHub credentials not detected locally; run `oic report pr --dir {} --github-token <PAT>` (or `gh auth login`) to open the Pull Request on {}.",
                                bundle_dir.display(),
                                gallery_repo
                            );
                        }
                    }

                    if cli.format == OutputFormat::Json {
                        print_json(&report)?;
                    } else if !report.pr_url.is_empty() {
                        println!("{}\t{}", report.id, report.pr_url);
                    } else {
                        println!("{}", report.id);
                    }
                } else {
                    let run_id = resolve_run_id(run)?;
                    let md_arg = md.ok_or_else(|| {
                        OicError::General(
                            "pass either `--dir <GALLERY_BUNDLE_DIR>` or `--md <REPORT_MD>`".to_string(),
                        )
                    })?;
                    let (report_md, metrics_raw, mut violations) =
                        validate_report_inputs(&md_arg, metrics.as_deref(), &waveform)?;
                    if let Some(ref rev_note) = note {
                        violations.extend(redact::scan_text("report.note", rev_note));
                    }
                    if !violations.is_empty() {
                        if cli.format == OutputFormat::Json {
                            emit_violations_stderr(&violations, OutputFormat::Json);
                            return Err(OicError::Redaction(violations.len(), Vec::new()));
                        }
                        return Err(OicError::Redaction(violations.len(), violations));
                    }

                    for wf in &waveform {
                        if !wf.is_file() {
                            return Err(OicError::General(format!(
                                "waveform image file does not exist: {}",
                                wf.display()
                            )));
                        }
                    }
                    let wf_refs: Vec<&Path> = waveform.iter().map(|p| p.as_path()).collect();
                    let (report, updated) =
                        api.submit_report(&run_id, &report_md, &metrics_raw, &wf_refs, note.as_deref())?;
                    let _ = stop_ping_daemon(find_workspace_run().as_ref().map(|(p, _)| p.as_path()));

                    if !cli.quiet {
                        let rev = report.revision.max(1);
                        if updated {
                            eprintln!(
                                "Updated pending preview report {} (v{}) for paper {} ({} waveform(s))",
                                report.id,
                                rev,
                                report.paper_uid,
                                report.waveform_urls.len()
                            );
                        } else {
                            eprintln!(
                                "Published pending preview report {} (v{}) for paper {} ({} waveform(s))",
                                report.id,
                                rev,
                                report.paper_uid,
                                report.waveform_urls.len()
                            );
                        }
                    }
                    if cli.format == OutputFormat::Json {
                        print_json(&report)?;
                    } else {
                        println!("{}", report.id);
                    }
                }
            }

            ReportCommands::Pr {
                dir,
                run,
                github_token,
                repo,
                note,
                pr_only,
            } => {
                let meta_paper = peek_bundle_paper_uid(&dir);
                let run_id_opt = if pr_only {
                    resolve_run_id_for_paper(&api, run, meta_paper.as_deref(), cli.quiet).ok()
                } else {
                    match resolve_run_id_for_paper(&api, run, meta_paper.as_deref(), cli.quiet) {
                        Ok(id) => Some(id),
                        Err(e) if e.to_string().contains("cross-paper mismatch") => return Err(e),
                        Err(_) => None,
                    }
                };
                let _ = gallery_pr::prebind_raw_bundle_dir_author(
                    &dir,
                    &api,
                    run_id_opt.as_deref(),
                );
                let (mut bundle, mut violations) = gallery_pr::validate_bundle_dir(&dir)?;
                if let Some(ref rev_note) = note {
                    violations.extend(redact::scan_text("report.note", rev_note));
                }
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                let gh_tok = gallery_pr::discover_github_token(github_token.as_deref())
                    .ok_or_else(|| {
                        OicError::Auth(
                            "GitHub token required to submit PR to openic-gallery (pass `--github-token <PAT>`, export `GITHUB_TOKEN`, or run `gh auth login`)".to_string(),
                        )
                    })?;

                let mut bound_login = gallery_pr::enforce_token_bound_bundle_author(
                    &api,
                    &mut bundle,
                    run_id_opt.as_deref(),
                )
                .ok();

                let mut live_report_opt = None;
                if !pr_only {
                    if let Some(ref run_id) = run_id_opt {
                        let wf_refs: Vec<&Path> =
                            bundle.asset_abs_paths.iter().map(|p| p.as_path()).collect();
                        if let Ok((rep, updated)) = api.submit_report_full(
                            run_id,
                            &bundle.report_md,
                            &bundle.synthesized_metrics_json,
                            &wf_refs,
                            note.as_deref(),
                            Some(&bundle.slug),
                            Some(&bundle.meta_raw),
                            None,
                            None,
                        ) {
                            if !cli.quiet {
                                eprintln!(
                                    "[Track 1/2] {} pending online preview {} (v{}, slug={}) — room peers synced to 5/5.",
                                    if updated { "Updated" } else { "Published" },
                                    rep.id,
                                    rep.revision.max(1),
                                    bundle.slug
                                );
                            }
                            if let Some(server_login) =
                                gallery_pr::apply_server_mode_attribution(&mut bundle, &rep)
                            {
                                bound_login = Some(server_login);
                            }
                            let _ = stop_ping_daemon(find_workspace_run().as_ref().map(|(p, _)| p.as_path()));
                            live_report_opt = Some(rep);
                        }
                    }
                }

                let pr = gallery_pr::submit_github_pull_request(
                    &bundle,
                    &gh_tok,
                    Some(&repo),
                    bound_login.as_deref(),
                )?;
                if let Some(ref rep) = live_report_opt {
                    if let Ok(linked) =
                        api.attach_report_pr(&rep.id, &bundle.slug, &pr.pr_url, pr.pr_number)
                    {
                        live_report_opt = Some(linked);
                    }
                }

                if !cli.quiet {
                    eprintln!(
                        "[Track 2/2] {} Pull Request #{} on {} -> {}",
                        if pr.updated_existing { "Updated" } else { "Opened" },
                        pr.pr_number,
                        pr.repo,
                        pr.pr_url
                    );
                }

                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "pullRequest": pr,
                        "report": live_report_opt,
                    }))?;
                } else {
                    println!("{}", pr.pr_url);
                }
            }

            ReportCommands::Update {
                report,
                run,
                md,
                metrics,
                waveform,
                append_waveforms,
                clear_waveforms,
                note,
            } => {
                let target_id = if let Some(rep_id) = report
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    rep_id
                } else {
                    resolve_run_id(run)?
                };

                let mut violations = Vec::new();
                let report_md_opt = if let Some(ref md_arg) = md {
                    let content = read_file_or_stdin(md_arg)?;
                    if content.trim().is_empty() {
                        return Err(OicError::General(
                            "--md content cannot be empty when updating report".to_string(),
                        ));
                    }
                    violations.extend(redact::scan_text("report.md", &content));
                    Some(content)
                } else {
                    None
                };

                let metrics_opt = if let Some(ref mp) = metrics {
                    let raw = fs::read_to_string(mp)
                        .map_err(|e| {
                            OicError::General(format!("cannot read {}: {e}", mp.display()))
                        })?
                        .trim_start_matches('\u{feff}')
                        .to_string();
                    serde_json::from_str::<serde_json::Value>(&raw).map_err(|e| {
                        OicError::General(format!("invalid JSON in {}: {e}", mp.display()))
                    })?;
                    violations.extend(redact::scan_text("metrics.json", &raw));
                    Some(raw)
                } else {
                    None
                };

                if let Some(ref rev_note) = note {
                    violations.extend(redact::scan_text("report.note", rev_note));
                }

                for wf in &waveform {
                    if let Some(v) = redact::check_waveform_filename(wf) {
                        violations.push(v);
                    }
                }
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                for wf in &waveform {
                    if !wf.is_file() {
                        return Err(OicError::General(format!(
                            "waveform image file does not exist: {}",
                            wf.display()
                        )));
                    }
                }

                if report_md_opt.is_none()
                    && metrics_opt.is_none()
                    && waveform.is_empty()
                    && !clear_waveforms
                    && note.as_deref().map(str::trim).unwrap_or("").is_empty()
                {
                    return Err(OicError::General(
                        "nothing to update: pass at least one of `--md`, `--metrics`, `--waveform`, `--clear-waveforms`, or `--note`".to_string(),
                    ));
                }

                let waveform_mode = if clear_waveforms {
                    "replace"
                } else if append_waveforms {
                    "append"
                } else {
                    "preserve"
                };

                let wf_refs: Vec<&Path> = waveform.iter().map(|p| p.as_path()).collect();
                let updated_rep = api.update_report(
                    &target_id,
                    report_md_opt.as_deref(),
                    metrics_opt.as_deref(),
                    &wf_refs,
                    waveform_mode,
                    note.as_deref(),
                )?;

                if !cli.quiet {
                    let rev = updated_rep.revision.max(1);
                    eprintln!(
                        "Updated desensitized report {} (v{}) for paper {} ({} waveform(s))",
                        updated_rep.id,
                        rev,
                        updated_rep.paper_uid,
                        updated_rep.waveform_urls.len()
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&updated_rep)?;
                } else {
                    println!("{}", updated_rep.id);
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
                    println!("Author:       {} ({} / {})", report.author_handle, report.harness, report.model);
                    if !report.revision_note.is_empty() {
                        println!("Revision:     {}", report.revision_note);
                    }
                    println!("Waveforms:    {}", report.waveform_urls.join(", "));
                    println!("\n{}", report.report_md);
                }
            }

            ReportCommands::Withdraw {
                report,
                run,
                pr,
                repo,
                github_token,
                reason,
                keep_pr,
                pr_only,
                keep_branch,
            } => {
                if let Some(ref r) = reason {
                    let violations = redact::scan_text("report.withdrawReason", r);
                    if !violations.is_empty() {
                        if cli.format == OutputFormat::Json {
                            emit_violations_stderr(&violations, OutputFormat::Json);
                            return Err(OicError::Redaction(violations.len(), Vec::new()));
                        }
                        return Err(OicError::Redaction(violations.len(), violations));
                    }
                }

                // Resolve optional live preview target (`rep-...`, gallery slug, or `run-...`)
                let explicit_target = report
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| resolve_run_id(run).ok());

                if !pr_only && explicit_target.is_none() {
                    return Err(OicError::General(
                        "specify `--report <REPORT_ID_OR_SLUG>`, `--run <RUN_ID>`, run inside an active workspace, or pass `--pr <PR_NUM_OR_URL> --pr-only`".to_string(),
                    ));
                }

                // Inspect live report first so we can discover linked PR metadata before deleting
                let inspected_report = if let Some(ref target) = explicit_target {
                    match api.inspect_report(target) {
                        Ok(rep) => Some(rep),
                        Err(e) if pr_only && pr.is_some() => {
                            let _ = e;
                            None
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };

                // Resolve target GitHub PR (explicit `--pr` takes precedence over report's linked PR)
                let resolved_pr: Option<(String, i32)> = if let Some(ref pr_ref) = pr {
                    Some(gallery_pr::parse_pr_ref(pr_ref, &repo)?)
                } else if let Some(ref rep) = inspected_report {
                    if !rep.pr_url.trim().is_empty() {
                        gallery_pr::parse_pr_ref(&rep.pr_url, &repo).ok()
                    } else if rep.pr_number > 0 {
                        Some((repo.clone(), rep.pr_number))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if pr_only && resolved_pr.is_none() {
                    return Err(OicError::General(
                        "no GitHub Pull Request found to close (pass `--pr <NUMBER_OR_URL>` or ensure the report has a linked PR)".to_string(),
                    ));
                }

                // Step 1: Close linked/specified GitHub PR unless `--keep-pr`
                let mut closed_pr: Option<gallery_pr::ClosedGalleryPr> = None;
                if !keep_pr {
                    if let Some((pr_repo, pr_num)) = resolved_pr {
                        let gh_tok = gallery_pr::discover_github_token(github_token.as_deref())
                            .ok_or_else(|| {
                                OicError::Auth(format!(
                                    "GitHub token required to close Pull Request #{pr_num} on {pr_repo} (pass `--github-token <PAT>`, export `GITHUB_TOKEN`, run `gh auth login`, or pass `--keep-pr` to withdraw only the OpenIC online preview)"
                                ))
                            })?;
                        let closed = gallery_pr::close_github_pull_request(
                            Some(&pr_repo),
                            pr_num,
                            &gh_tok,
                            reason.as_deref(),
                            !keep_branch,
                        )?;
                        if !cli.quiet {
                            let state_label = if closed.already_closed {
                                "Pull Request already closed"
                            } else {
                                "Closed Pull Request"
                            };
                            eprintln!(
                                "[PR] {} #{} on {} -> {}{}",
                                state_label,
                                closed.pr_number,
                                closed.repo,
                                closed.pr_url,
                                if closed.branch_deleted {
                                    format!(" (deleted branch {})", closed.deleted_branch)
                                } else {
                                    String::new()
                                }
                            );
                        }
                        closed_pr = Some(closed);
                    }
                }

                // Step 2: Withdraw online preview on OpenIC (or detach closed PR if `--pr-only`)
                let mut withdrawn_result: Option<models::WithdrawReportResult> = None;
                let mut detached_report: Option<models::DesignReport> = None;
                if !pr_only {
                    let target_id = inspected_report
                        .as_ref()
                        .map(|r| r.id.clone())
                        .or(explicit_target)
                        .unwrap();
                    let res = api.withdraw_report(&target_id, reason.as_deref())?;
                    if !cli.quiet {
                        eprintln!(
                            "[Preview] Withdrew pending preview report {} on {} (reverted {} run(s) back to 4/5 simulated).",
                            res.report.id,
                            res.report.paper_uid,
                            res.affected_run_ids.len()
                        );
                    }
                    withdrawn_result = Some(res);
                } else if let Some(ref rep) = inspected_report {
                    if let Ok(updated) = api.clear_report_pr(&rep.id) {
                        if !cli.quiet {
                            eprintln!(
                                "[Preview] Kept online preview {} and detached closed PR metadata (status={}).",
                                updated.id, updated.review_status
                            );
                        }
                        detached_report = Some(updated);
                    }
                }

                if cli.format == OutputFormat::Json {
                    print_json(&serde_json::json!({
                        "withdrawnPreview": withdrawn_result,
                        "detachedPreview": detached_report,
                        "closedPullRequest": closed_pr,
                    }))?;
                } else if let Some(ref w) = withdrawn_result {
                    println!("{}", w.report.id);
                } else if let Some(ref c) = closed_pr {
                    println!("{}", c.pr_url);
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
) -> Result<(String, String, Vec<Violation>), OicError> {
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

    let mut violations = redact::scan_text("report.md", &report_md);
    if !metrics_raw.is_empty() {
        violations.extend(redact::scan_text("metrics.json", &metrics_raw));
    }
    for wf in waveforms {
        if let Some(v) = redact::check_waveform_filename(wf) {
            violations.push(v);
        }
    }
    Ok((report_md, metrics_raw, violations))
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
            eprintln!("Waiting for confirmation. Resume with oic run ping --state resume");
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
