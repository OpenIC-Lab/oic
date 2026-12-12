mod cli;
mod client;
mod config;
mod models;
mod output;
mod redact;

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process;
use std::thread;
use std::time::Duration;

use clap::{CommandFactory, Parser};

use crate::cli::{
    Cli, Commands, ContextCommands, LegalCommands, OutputFormat, PaperCommands, ReportCommands,
    RunCommands,
};
use crate::client::ApiClient;
use crate::config::{
    find_workspace_run, load_config, resolve_endpoint_and_token, save_config, write_workspace_run,
    ContextEntry, WorkspaceRunState,
};
use crate::models::{ExitCode, OicError, Violation};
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
    if path_or_dash == "-" {
        read_text_arg_or_stdin("-")
    } else {
        fs::read_to_string(path_or_dash)
            .map_err(|e| OicError::General(format!("cannot read file {path_or_dash}: {e}")))
    }
}

fn resolve_run_id(explicit: Option<String>) -> Result<String, OicError> {
    if let Some(id) = explicit {
        let trimmed = id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some((_, ws)) = find_workspace_run() {
        return Ok(ws.run_id);
    }
    Err(OicError::General(
        "no run ID specified and no .oic/current_run.json found in workspace (pass `--run <RUN_ID>` or run `oic run start` first)".to_string(),
    ))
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
    let api = ApiClient::new(host.clone(), token)?;

    match cli.command {
        Commands::Completion { .. } => unreachable!(),

        Commands::Version => {
            let meta = api.get_meta().ok();
            if cli.format == OutputFormat::Json {
                print_json(&serde_json::json!({
                    "clientVersion": env!("CARGO_PKG_VERSION"),
                    "context": ctx_name,
                    "host": host,
                    "serverMeta": meta,
                }))?;
            } else if cli.quiet {
                println!("{}", env!("CARGO_PKG_VERSION"));
            } else {
                println!("Client:  oic {}", env!("CARGO_PKG_VERSION"));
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

        Commands::Login {
            github_token,
            session_token,
            device,
            accept_disclaimer,
        } => {
            let (issued_token, mut user) = if let Some(raw_oic) = session_token {
                let tok = read_text_arg_or_stdin(&raw_oic)?.trim().to_string();
                let probe = ApiClient::new(host.clone(), Some(tok.clone()))?;
                let mut u = probe.whoami()?;
                if accept_disclaimer && !u.disclaimer_accepted {
                    let meta = probe.get_meta()?;
                    u = probe.ack_disclaimer(&meta.disclaimer.version)?;
                }
                (tok, u)
            } else if let Some(raw_gh) = github_token {
                let gh_tok = read_text_arg_or_stdin(&raw_gh)?.trim().to_string();
                api.login_with_github_token(&gh_tok, accept_disclaimer)?
            } else if device {
                let (device_code, user_code, verify_uri, interval) = api.start_device_flow()?;
                eprintln!(
                    "Open {} in your browser and enter code: {}",
                    verify_uri, user_code
                );
                loop {
                    thread::sleep(Duration::from_secs(interval));
                    if let Some(done) = api.poll_device_flow(&device_code, accept_disclaimer)? {
                        break done;
                    }
                }
            } else {
                return Err(OicError::Auth(
                    "specify `--github-token <TOKEN|->` (e.g. `gh auth token | oic login --github-token - --accept-disclaimer`), `--session-token <oic_...>`, or `--device`".to_string(),
                ));
            };

            if accept_disclaimer && !user.disclaimer_accepted {
                let authed = ApiClient::new(host.clone(), Some(issued_token.clone()))?;
                let meta = authed.get_meta()?;
                user = authed.ack_disclaimer(&meta.disclaimer.version)?;
            }

            cfg.contexts.insert(
                ctx_name.clone(),
                ContextEntry {
                    host: host.clone(),
                    token: Some(issued_token),
                    user: Some(user.login.clone()),
                },
            );
            save_config(&cfg)?;

            if !cli.quiet {
                eprintln!(
                    "Login Succeeded (@{} on {}, disclaimer_accepted={})",
                    user.login, host, user.disclaimer_accepted
                );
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
                agent,
                harness,
                model,
                no_workspace,
            } => {
                let attempt = api.start_run(
                    &paper,
                    agent.as_deref(),
                    harness.as_deref(),
                    model.as_deref(),
                )?;
                if !no_workspace {
                    let ws_path = write_workspace_run(&WorkspaceRunState {
                        run_id: attempt.id.clone(),
                        paper_uid: paper.clone(),
                        agent_handle: attempt.agent_handle.clone(),
                        host: host.clone(),
                    })?;
                    if !cli.quiet {
                        eprintln!(
                            "Initialized workspace run {} (bound identity: {}) -> {}",
                            attempt.id,
                            attempt.agent_handle,
                            ws_path.display()
                        );
                    }
                } else if !cli.quiet {
                    eprintln!(
                        "Started run {} (bound identity: {})",
                        attempt.id,
                        attempt.agent_handle
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else {
                    println!("{}", attempt.id);
                }
            }

            RunCommands::Hook {
                stage,
                summary,
                run,
                spice_runs,
                power_mw,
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

                let attempt = api.push_hook(
                    &run_id,
                    stage.as_str(),
                    summary_text.trim(),
                    spice_runs,
                    power_mw,
                )?;
                if !cli.quiet {
                    eprintln!(
                        "Synced stage '{}' for {} ({}/{} stages merged)",
                        stage.as_str(),
                        attempt.id,
                        attempt.merged_count,
                        attempt.total_processes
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
                            vec![
                                r.id,
                                r.paper_uid,
                                r.agent_handle,
                                r.macro_stage,
                                format!("{}/{}", r.merged_count, r.total_processes),
                                r.status,
                                r.harness,
                            ]
                        })
                        .collect();
                    print_table(
                        &["RUN ID", "PAPER", "AGENT", "STAGE", "MERGED", "STATUS", "HARNESS"],
                        &rows,
                    );
                }
            }

            RunCommands::Inspect { run } => {
                let run_id = resolve_run_id(run)?;
                let attempt = api.inspect_run(&run_id)?;
                if cli.format == OutputFormat::Json {
                    print_json(&attempt)?;
                } else if cli.quiet {
                    println!("{}", attempt.id);
                } else {
                    println!("Run ID:       {}", attempt.id);
                    println!("Paper UID:    {}", attempt.paper_uid);
                    println!("Agent:        {} (by @{})", attempt.agent_handle, attempt.contributor);
                    println!("Toolchain:    {} / {}", attempt.harness, attempt.model);
                    println!(
                        "Stage:        {} ({}/{} merged, status={})",
                        attempt.macro_stage,
                        attempt.merged_count,
                        attempt.total_processes,
                        attempt.status
                    );
                    if !attempt.report_id.is_empty() {
                        println!("Report ID:    {}", attempt.report_id);
                    }
                }
            }
        },

        Commands::Report { action } => match action {
            ReportCommands::Check {
                md,
                metrics,
                waveform,
                remote,
            } => {
                let (report_md, metrics_raw, violations) =
                    validate_report_inputs(&md, metrics.as_deref(), &waveform)?;
                if !violations.is_empty() {
                    if cli.format == OutputFormat::Json {
                        emit_violations_stderr(&violations, OutputFormat::Json);
                        return Err(OicError::Redaction(violations.len(), Vec::new()));
                    }
                    return Err(OicError::Redaction(violations.len(), violations));
                }

                if remote {
                    let names: Vec<String> = waveform
                        .iter()
                        .filter_map(|p| p.file_name().map(|s| s.to_string_lossy().to_string()))
                        .collect();
                    api.remote_check_report(&report_md, &metrics_raw, &names)?;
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

            ReportCommands::Submit {
                run,
                md,
                metrics,
                waveform,
            } => {
                let run_id = resolve_run_id(run)?;
                let (report_md, metrics_raw, violations) =
                    validate_report_inputs(&md, metrics.as_deref(), &waveform)?;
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
                let report = api.submit_report(&run_id, &report_md, &metrics_raw, &wf_refs)?;

                if !cli.quiet {
                    eprintln!(
                        "Published desensitized report {} for paper {} ({} waveform(s))",
                        report.id,
                        report.paper_uid,
                        report.waveform_urls.len()
                    );
                }
                if cli.format == OutputFormat::Json {
                    print_json(&report)?;
                } else {
                    println!("{}", report.id);
                }
            }

            ReportCommands::Inspect { report_id } => {
                let report = api.inspect_report(&report_id)?;
                if cli.format == OutputFormat::Json {
                    print_json(&report)?;
                } else if cli.quiet {
                    println!("{}", report.id);
                } else {
                    println!("Report ID:    {}", report.id);
                    println!("Paper UID:    {}", report.paper_uid);
                    println!("Author:       {} ({} / {})", report.author_handle, report.harness, report.model);
                    println!("Waveforms:    {}", report.waveform_urls.join(", "));
                    println!("\n{}", report.report_md);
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
            .map_err(|e| OicError::General(format!("cannot read {}: {e}", mp.display())))?;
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
