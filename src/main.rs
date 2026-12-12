mod cli;
mod client;
mod config;
mod e2ee;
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
    RunCommands, ShareCommands,
};
use crate::client::ApiClient;
use crate::config::{
    find_workspace_run, load_config, resolve_endpoint_and_token, save_config,
    save_workspace_run_at, write_workspace_run, ContextEntry, WorkspaceRunState,
};
use crate::models::{AgentChannelMessage, ExitCode, OicError, Violation};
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

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(val) = std::env::var(k) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn has_binary_in_path(bin: &str) -> bool {
    let Some(path_os) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_os) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{bin}.exe"));
            if exe.is_file() {
                return true;
            }
        }
    }
    false
}

/// Automatically probes the executing Agent runtime, base model, local EDA tools on `PATH`,
/// and derives a desensitized unique instance slug without requiring manual user input.
fn auto_detect_runtime_metadata(
    explicit_agent: Option<&str>,
    explicit_harness: Option<&str>,
    explicit_model: Option<&str>,
) -> (String, String, String) {
    let detect_runner = || -> &'static str {
        if std::env::var_os("CLAUDECODE").is_some()
            || std::env::var_os("CLAUDE_CODE_ENTRYPOINT").is_some()
        {
            "Claude Code"
        } else if std::env::var_os("CODEX_SANDBOX").is_some()
            || std::env::var_os("CODEX_ENV").is_some()
            || std::env::var_os("CODEX_CI").is_some()
        {
            "Codex CLI"
        } else if std::env::var_os("GEMINI_CLI").is_some()
            || std::env::var_os("ANTIGRAVITY_CLI").is_some()
        {
            "Gemini CLI"
        } else if std::env::var_os("CURSOR_TRACE_ID").is_some() {
            "Cursor Agent"
        } else if std::env::var_os("AIDER_MODEL").is_some() {
            "Aider"
        } else {
            "oic CLI"
        }
    };

    let runner = detect_runner();

    let detected_model = explicit_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
        .or_else(|| {
            first_non_empty_env(&[
                "ANTHROPIC_MODEL",
                "CLAUDE_MODEL",
                "OPENAI_MODEL",
                "CODEX_MODEL",
                "GEMINI_MODEL",
                "GOOGLE_GEMINI_MODEL",
                "DEEPSEEK_MODEL",
                "QWEN_MODEL",
                "AIDER_MODEL",
                "LLM_MODEL",
                "MODEL",
            ])
        })
        .unwrap_or_else(|| match runner {
            "Claude Code" => "Claude".to_string(),
            "Codex CLI" => "GPT / Codex".to_string(),
            "Gemini CLI" => "Gemini".to_string(),
            _ if std::env::var_os("ANTHROPIC_API_KEY").is_some() => "Claude".to_string(),
            _ if std::env::var_os("DEEPSEEK_API_KEY").is_some() => "DeepSeek".to_string(),
            _ if std::env::var_os("GEMINI_API_KEY").is_some() => "Gemini".to_string(),
            _ if std::env::var_os("OPENAI_API_KEY").is_some() => "OpenAI".to_string(),
            _ if std::env::var_os("DASHSCOPE_API_KEY").is_some() => "Qwen".to_string(),
            _ => "OpenIC Agent".to_string(),
        });

    let detected_harness = explicit_harness
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let eda_probes = [
                ("spectre", "Spectre"),
                ("ngspice", "Ngspice"),
                ("xyce", "Xyce"),
                ("xschem", "Xschem"),
                ("klayout", "KLayout"),
                ("magic", "Magic"),
                ("netgen", "Netgen"),
                ("openroad", "OpenROAD"),
                ("yosys", "Yosys"),
                ("verilator", "Verilator"),
            ];
            let mut found_eda = Vec::new();
            for (bin, label) in eda_probes {
                if has_binary_in_path(bin) {
                    found_eda.push(label);
                    if found_eda.len() >= 3 {
                        break;
                    }
                }
            }
            if found_eda.is_empty() {
                runner.to_string()
            } else {
                format!("{runner} + {}", found_eda.join(" / "))
            }
        });

    let detected_agent = explicit_agent
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let lower_m = detected_model.to_ascii_lowercase();
            let prefix = if lower_m.contains("claude") || lower_m.contains("sonnet") || lower_m.contains("opus") {
                "claude"
            } else if lower_m.contains("deepseek") {
                "deepseek"
            } else if lower_m.contains("gemini") {
                "gemini"
            } else if lower_m.contains("gpt") || lower_m.contains("codex") || lower_m.contains("openai") {
                "codex"
            } else if lower_m.contains("qwen") {
                "qwen"
            } else if lower_m.contains("grok") {
                "grok"
            } else {
                "agent"
            };

            // Derive a short desensitized 4-hex fingerprint from working dir + host + pid without exposing raw paths
            let mut h: u32 = 0x811c_9dc5;
            let host_seed = first_non_empty_env(&["HOSTNAME", "COMPUTERNAME"]).unwrap_or_default();
            let cwd_seed = std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            for b in host_seed.bytes().chain(cwd_seed.bytes()) {
                h ^= u32::from(b);
                h = h.wrapping_mul(0x0100_0193);
            }
            h ^= process::id().wrapping_mul(0x9e37);
            format!("{prefix}-{:04x}", h & 0xffff)
        });

    (detected_agent, detected_harness, detected_model)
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
            token_arg,
            github_token,
            session_token,
            device,
            accept_disclaimer,
        } => {
            let direct_oic_token = session_token
                .or(token_arg)
                .or_else(|| cli.token.clone().filter(|t| !t.trim().is_empty()));

            let (issued_token, mut user) = if let Some(raw_oic) = direct_oic_token {
                let tok = read_text_arg_or_stdin(&raw_oic)?.trim().to_string();
                let probe = ApiClient::new(host.clone(), Some(tok.clone()))?;
                let mut u = probe.whoami()?;
                // Connecting an Agent via a platform-issued `oic_...` token implies agreeing to community compliance rules.
                if !u.disclaimer_accepted {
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
                    "specify an account-bound OpenIC token (`oic login --host <URL> --token <oic_...>`), `--github-token <TOKEN|->`, or `--device`".to_string(),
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
                let (resolved_agent, resolved_harness, resolved_model) =
                    auto_detect_runtime_metadata(
                        agent.as_deref(),
                        harness.as_deref(),
                        model.as_deref(),
                    );
                let (e2e_sec, e2e_pub) = e2ee::generate_keypair_b64()?;
                let attempt = api.start_run(
                    &paper,
                    Some(resolved_agent.as_str()),
                    Some(resolved_harness.as_str()),
                    Some(resolved_model.as_str()),
                    if no_workspace {
                        None
                    } else {
                        Some(e2e_pub.as_str())
                    },
                )?;
                if !no_workspace {
                    let ws_path = write_workspace_run(&WorkspaceRunState {
                        run_id: attempt.id.clone(),
                        paper_uid: attempt.paper_uid.clone().chars().next().map(|_| attempt.paper_uid.clone()).unwrap_or_else(|| paper.clone()),
                        agent_handle: attempt.agent_handle.clone(),
                        host: host.clone(),
                        channel_secret_key: Some(e2e_sec),
                        channel_public_key: Some(e2e_pub),
                        last_inbox_seq: 0,
                    })?;
                    if !cli.quiet {
                        eprintln!(
                            "Initialized workspace run {} (identity: {}, model: {}, harness: {}, E2EE ready) -> {}",
                            attempt.id,
                            attempt.agent_handle,
                            resolved_model,
                            resolved_harness,
                            ws_path.display()
                        );
                    }
                } else if !cli.quiet {
                    eprintln!(
                        "Started run {} (identity: {}, model: {}, harness: {})",
                        attempt.id,
                        attempt.agent_handle,
                        resolved_model,
                        resolved_harness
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

        Commands::Share { action } => match action {
            ShareCommands::Peers { paper, run } => {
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

                let snap = api.get_task_peers(&paper_uid)?;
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
                        "specify `--to <RUN_ID_OR_AGENT_HANDLE>` for point-to-point messaging or `--broadcast` for task-wide sync".to_string(),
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
                    let snap = api.get_task_peers(&my_paper_uid)?;
                    let norm_handle = if target_spec.starts_with('@') || target_spec.starts_with("run-") {
                        target_spec.to_ascii_lowercase()
                    } else {
                        format!("@{}", target_spec.to_ascii_lowercase())
                    };
                    let peer_pubkey = snap
                        .peers
                        .iter()
                        .find(|p| {
                            p.run_id == target_spec
                                || p.agent_handle.to_ascii_lowercase() == target_spec.to_ascii_lowercase()
                                || p.agent_handle.to_ascii_lowercase() == norm_handle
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
