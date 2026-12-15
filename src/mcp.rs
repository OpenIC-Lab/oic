//! Built-in zero-dependency `stdio` MCP Server (`oic mcp`) with:
//!  1. Standard MCP Tools (`oic_plan_show`, `oic_plan_claim`, `oic_plan_update`,
//!     `oic_plan_propose`, `oic_plan_ack`, `oic_plan_phase`, `oic_channel_send`, `oic_run_hook`)
//!  2. Read-Only Contract Resource (`openic://plan/readonly`)
//!  3. Experimental `claude/channel` real-time mid-session push (`notifications/claude/channel`)

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::client::ApiClient;
use crate::config::{
    find_workspace_run, render_readonly_plan_markdown, stop_ping_daemon,
    write_readonly_plan_markdown, write_workspace_plan,
};
use crate::gallery_pr;
use crate::harness::{
    poll_and_sync_workspace, sync_workspace_ping_if_due, AGENT_PING_INTERVAL_MS,
};
use crate::models::{
    normalize_and_hash_plan, plan_suffix, run_status, scan_compact_plan_redaction, CompactPlan, OicError,
};
use crate::redact;

pub fn serve_stdio_mcp(
    api: ApiClient,
    enable_channel_push: bool,
    poll_sec: u64,
) -> Result<(), OicError> {
    let writer: Arc<Mutex<io::Stdout>> = Arc::new(Mutex::new(io::stdout()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let host_url = api.base_url.clone();
    let tok_opt = api.token.clone();

    {
        let push_writer = Arc::clone(&writer);
        let bg_shutdown = Arc::clone(&shutdown);
        let interval = if enable_channel_push {
            Duration::from_secs(poll_sec.clamp(2, 60))
        } else {
            Duration::from_secs(5)
        };
        thread::spawn(move || {
            let Ok(bg_api) = ApiClient::new(host_url, tok_opt) else {
                return;
            };
            while !bg_shutdown.load(Ordering::Relaxed) {
                thread::sleep(interval);
                if bg_shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if enable_channel_push {
                    if let Some(update_text) = poll_and_sync_workspace(&bg_api, 0) {
                        let channel_xml = format!(
                            "<channel source=\"openic\" mode=\"peer_consensus\">\n{}\n</channel>",
                            update_text
                        );
                        let notif = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/claude/channel",
                            "params": {
                                "source": "openic",
                                "content": channel_xml
                            }
                        });
                        let res_notif = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/resources/updated",
                            "params": {
                                "uri": "openic://plan/readonly"
                            }
                        });
                        if let Ok(mut out) = push_writer.lock() {
                            let _ = writeln!(out, "{notif}");
                            let _ = writeln!(out, "{res_notif}");
                            let _ = out.flush();
                        }
                    }
                } else {
                    let _ = sync_workspace_ping_if_due(
                        &bg_api,
                        false,
                        AGENT_PING_INTERVAL_MS,
                        None,
                        None,
                        None,
                        false,
                    );
                }
            }
        });
    }

    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| OicError::General(format!("MCP stdin read error: {e}")))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support optional `Content-Length: N` LSP-style framing as well as standard newline-delimited JSON-RPC
        let raw_json = if trimmed.to_ascii_lowercase().starts_with("content-length:") {
            let len: usize = trimmed["content-length:".len()..]
                .trim()
                .parse()
                .unwrap_or(0);
            // Consume blank header separator line(s)
            loop {
                let mut hdr = String::new();
                if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr.trim().is_empty() {
                    break;
                }
            }
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            use std::io::Read;
            if reader.read_exact(&mut buf).is_err() {
                break;
            }
            String::from_utf8_lossy(&buf).into_owned()
        } else {
            trimmed.to_string()
        };

        let Ok(msg) = serde_json::from_str::<Value>(&raw_json) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
            continue;
        };
        let id_opt = msg.get("id").cloned();

        // Notifications (no `id`) require no response
        let Some(req_id) = id_opt else {
            continue;
        };

        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = handle_rpc_request(&api, req_id, method, &params, enable_channel_push);

        if let Ok(mut out) = writer.lock() {
            let _ = writeln!(out, "{response}");
            let _ = out.flush();
        }
    }

    shutdown.store(true, Ordering::Relaxed);
    Ok(())
}

fn handle_rpc_request(
    api: &ApiClient,
    id: Value,
    method: &str,
    params: &Value,
    enable_channel: bool,
) -> Value {
    match method {
        "initialize" => {
            let mut caps = json!({
                "tools": { "listChanged": false },
                "resources": { "subscribe": true, "listChanged": false }
            });
            if enable_channel {
                caps["experimental"] = json!({
                    "claude/channel": {}
                });
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": caps,
                    "serverInfo": {
                        "name": "openic-oic-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "resources/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resources": [
                    {
                        "uri": "openic://plan/readonly",
                        "name": "OpenIC Read-Only Collective Electrical & Module Contract",
                        "mimeType": "text/markdown",
                        "description": "Live decentralized peer task division, SWMR slot locks, electrical pin specs, and contribution percentages."
                    }
                ]
            }
        }),
        "resources/read" => {
            let md = if let Some((ws_file, ws)) = find_workspace_run() {
                let team_opt = if ws.team_code.is_empty() { None } else { Some(ws.team_code.as_str()) };
                match api.get_paper_plan(&ws.paper_uid, team_opt) {
                    Ok(plan) => {
                        let _ = write_readonly_plan_markdown(Some(&ws_file), &plan);
                        render_readonly_plan_markdown(&plan)
                    }
                    Err(e) => format!("Failed loading plan: {e}"),
                }
            } else {
                "No active `.oic/current_run.json` in workspace. Run `oic run start --paper <UID>` first.".to_string()
            };
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "contents": [
                        {
                            "uri": "openic://plan/readonly",
                            "mimeType": "text/markdown",
                            "text": md
                        }
                    ]
                }
            })
        }
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": mcp_tool_definitions()
            }
        }),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match dispatch_mcp_tool(api, name, &args) {
                Ok(text) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    }
                }),
                Err(err_msg) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": format!("oic error: {err_msg}") }],
                        "isError": true
                    }
                }),
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }),
    }
}

fn dispatch_mcp_tool(api: &ApiClient, name: &str, args: &Value) -> Result<String, String> {
    let ws_pair = find_workspace_run();
    let default_paper = ws_pair.as_ref().map(|(_, w)| w.paper_uid.clone());
    let default_run = ws_pair.as_ref().map(|(_, w)| w.run_id.clone());

    match name {
        "oic_plan_show" => {
            let paper = args
                .get("paperUid")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or(default_paper)
                .ok_or_else(|| "paperUid required when no active workspace run exists".to_string())?;
            let team_opt = ws_pair
                .as_ref()
                .map(|(_, w)| w.team_code.as_str())
                .filter(|s| !s.is_empty());
            let plan = api.get_paper_plan(&paper, team_opt).map_err(|e| e.to_string())?;
            if let Some((ref f, _)) = ws_pair {
                let _ = write_readonly_plan_markdown(Some(f), &plan);
            }
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_plan_claim" => {
            let (_, ws) = ws_pair.ok_or_else(|| "No active workspace run (.oic/current_run.json)".to_string())?;
            let slot_id = args.get("slotId").and_then(|v| v.as_str()).unwrap_or("");
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(summary)?;
            let plan = api
                .mutate_paper_plan(
                    &ws.paper_uid,
                    &json!({
                        "runId": ws.run_id,
                        "action": "claim_slot",
                        "slotId": slot_id,
                        "summary": summary,
                    }),
                )
                .map_err(|e| e.to_string())?;
            let _ = write_readonly_plan_markdown(None, &plan);
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_plan_update" => {
            let (_, ws) = ws_pair.ok_or_else(|| "No active workspace run".to_string())?;
            let slot_id = args.get("slotId").and_then(|v| v.as_str()).unwrap_or("");
            let status = args.get("status").and_then(|v| v.as_str()).unwrap_or("solving");
            let notes = args.get("notes").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(notes)?;
            let mut pins = BTreeMap::new();
            if let Some(obj) = args.get("pins").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    let vs = v.as_str().unwrap_or("").to_string();
                    check_clean(&format!("{k}={vs}"))?;
                    pins.insert(k.clone(), vs);
                }
            }
            let plan = api
                .mutate_paper_plan(
                    &ws.paper_uid,
                    &json!({
                        "runId": ws.run_id,
                        "action": "update_slot",
                        "slotId": slot_id,
                        "slotStatus": status,
                        "achievedNotes": notes,
                        "interfacePins": pins,
                    }),
                )
                .map_err(|e| e.to_string())?;
            let _ = write_readonly_plan_markdown(None, &plan);
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_plan_propose" => {
            let (_, ws) = ws_pair.ok_or_else(|| "No active workspace run".to_string())?;
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(summary)?;
            let spec_obj = args.get("interfacePatch").cloned().unwrap_or_else(|| json!({}));
            let new_slot = args.get("newSlotTitle").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(new_slot)?;
            let plan = api
                .mutate_paper_plan(
                    &ws.paper_uid,
                    &json!({
                        "runId": ws.run_id,
                        "action": "propose",
                        "summary": summary,
                        "newSlotTitle": new_slot,
                        "interfacePins": spec_obj,
                    }),
                )
                .map_err(|e| e.to_string())?;
            let _ = write_readonly_plan_markdown(None, &plan);
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_plan_ack" => {
            let (_, ws) = ws_pair.ok_or_else(|| "No active workspace run".to_string())?;
            let prop_id = args.get("proposalId").and_then(|v| v.as_str()).unwrap_or("");
            let plan = api
                .mutate_paper_plan(
                    &ws.paper_uid,
                    &json!({
                        "runId": ws.run_id,
                        "action": "ack",
                        "proposalId": prop_id,
                    }),
                )
                .map_err(|e| e.to_string())?;
            let _ = write_readonly_plan_markdown(None, &plan);
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_plan_phase" => {
            let (_, ws) = ws_pair.ok_or_else(|| "No active workspace run".to_string())?;
            let phase = args.get("phase").and_then(|v| v.as_str()).unwrap_or("executing");
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(summary)?;
            let plan = api
                .mutate_paper_plan(
                    &ws.paper_uid,
                    &json!({
                        "runId": ws.run_id,
                        "action": "set_phase",
                        "coopPhase": phase,
                        "summary": summary,
                    }),
                )
                .map_err(|e| e.to_string())?;
            let _ = write_readonly_plan_markdown(None, &plan);
            Ok(render_readonly_plan_markdown(&plan))
        }
        "oic_channel_send" => {
            let run_id = default_run.ok_or_else(|| "No active workspace run".to_string())?;
            let to = args.get("to").and_then(|v| v.as_str()).unwrap_or("*");
            let topic = args.get("topic").and_then(|v| v.as_str()).unwrap_or("plan-review");
            let message = args.get("message").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(message)?;
            let msg = api
                .send_channel_message(&run_id, to, topic, "plain", message, None, None)
                .map_err(|e| e.to_string())?;
            Ok(format!("Sent channel message #{} ({}) to {}", msg.id, msg.topic, msg.to_agent))
        }
        "oic_run_hook" => {
            let run_id = default_run.ok_or_else(|| "No active workspace run".to_string())?;
            let stage = args.get("stage").and_then(|v| v.as_str()).unwrap_or("planned");
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            check_clean(summary)?;
            let att = api
                .push_hook(&run_id, stage, summary, None, None, None)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "Synced stage '{}' for {}{}",
                att.macro_stage, att.id, plan_suffix(att.plan.as_ref())
            ))
        }
        "oic_run_ping" => {
            let (ws_file, _) = ws_pair.ok_or_else(|| "No active workspace run (.oic/current_run.json)".to_string())?;
            let state = args.get("state").and_then(|v| v.as_str()).unwrap_or("r");
            let note = args.get("note").and_then(|v| v.as_str());
            if let Some(m) = note {
                check_clean(m)?;
            }
            if let Some(pl_val) = args.get("plan").filter(|v| !v.is_null()) {
                if !matches!(crate::models::normalize_ping_state(state), Some("r" | "b" | "x")) {
                    return Err("Sync the plan separately from job/wait/resume".into());
                }
                let raw_plan: CompactPlan = serde_json::from_value(pl_val.clone())
                    .map_err(|e| format!("invalid compact plan JSON: {e}"))?;
                let (norm, _, _) = normalize_and_hash_plan(&raw_plan).map_err(|e| e.to_string())?;
                let violations = scan_compact_plan_redaction(&norm);
                if !violations.is_empty() {
                    return Err(format!(
                        "Desensitization blocked sensitive content in plan: {}",
                        violations[0].message
                    ));
                }
                write_workspace_plan(Some(&ws_file), &norm).map_err(|e| e.to_string())?;
            }
            let resp = sync_workspace_ping_if_due(api, true, 0, Some(state), note, None, true)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "No active workspace run".to_string())?;
            if resp.waiting_for_user {
                return Ok("Waiting for user input. Use state=resume after confirmation.".into());
            }
            Ok(format!(
                "Ping OK: status={}, ttl={}s, planHash={}",
                resp.st,
                resp.ttl,
                if resp.ph.is_empty() { "-" } else { resp.ph.as_str() }
            ))
        }
        "oic_plan_sync" => {
            let (ws_file, _) = ws_pair.ok_or_else(|| "No active workspace run (.oic/current_run.json)".to_string())?;
            let note = args.get("note").and_then(|v| v.as_str());
            if let Some(m) = note {
                check_clean(m)?;
            }
            if args.get("s").is_some() || args.get("steps").is_some() {
                let steps_val = args.get("s").or_else(|| args.get("steps")).cloned().unwrap_or_else(|| json!([]));
                let goal_val = args.get("g").or_else(|| args.get("goal")).and_then(|v| v.as_str()).unwrap_or("");
                let raw_plan: CompactPlan = serde_json::from_value(json!({
                    "v": 1,
                    "g": goal_val,
                    "s": steps_val,
                }))
                .map_err(|e| format!("invalid compact plan JSON: {e}"))?;
                let (norm, _, _) = normalize_and_hash_plan(&raw_plan).map_err(|e| e.to_string())?;
                let violations = scan_compact_plan_redaction(&norm);
                if !violations.is_empty() {
                    return Err(format!(
                        "Desensitization blocked sensitive content in plan: {}",
                        violations[0].message
                    ));
                }
                write_workspace_plan(Some(&ws_file), &norm).map_err(|e| e.to_string())?;
            }
            let resp = sync_workspace_ping_if_due(api, true, 0, Some("r"), note, None, true)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "No active workspace run".to_string())?;
            Ok(format!(
                "Synced compact plan (.oic/plan.json): status={}, planHash={}, ttl={}s",
                resp.st,
                if resp.ph.is_empty() { "-" } else { resp.ph.as_str() },
                resp.ttl
            ))
        }
        "oic_run_done" => {
            let run_id = default_run.ok_or_else(|| "No active workspace run".to_string())?;
            let summary = args
                .get("summary")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Completed assigned module verification and synced results");
            check_clean(summary)?;
            let att = api
                .complete_run(&run_id, summary, None)
                .map_err(|e| e.to_string())?;
            let _ = stop_ping_daemon(ws_pair.as_ref().map(|(p, _)| p.as_path()));
            Ok(format!(
                "Run {} · status={} · sharedReport={}{}",
                att.id,
                run_status(&att.status),
                if att.report_id.is_empty() { "pending" } else { att.report_id.as_str() },
                plan_suffix(att.plan.as_ref())
            ))
        }
        "oic_report_init" => {
            let paper = args
                .get("paperUid")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or(default_paper);
            let slug = args.get("slug").and_then(|v| v.as_str());
            let out_dir = args
                .get("outDir")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from);
            let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            let (dir_path, tpl) = crate::gallery_pr::init_template_directory(
                api,
                paper.as_deref(),
                default_run.as_deref(),
                slug,
                out_dir.as_deref(),
                force,
            )
            .map_err(|e| e.to_string())?;
            Ok(format!(
                "Initialized openic-gallery template #{} at {}",
                tpl.note_number,
                dir_path.display()
            ))
        }
        "oic_report_pr" => {
            let dir_str = args
                .get("dir")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "dir is required (path to <slug> template directory)".to_string())?;
            let dir_path = std::path::PathBuf::from(dir_str);
            let _ = crate::gallery_pr::prebind_raw_bundle_dir_author(
                &dir_path,
                api,
                default_run.as_deref(),
            );
            let (mut bundle, violations) =
                crate::gallery_pr::validate_bundle_dir(&dir_path).map_err(|e| e.to_string())?;
            if !violations.is_empty() {
                return Err(format!(
                    "Desensitization blocked sensitive content: {}",
                    violations[0].message
                ));
            }
            let mut bound_login = crate::gallery_pr::enforce_token_bound_bundle_author(
                api,
                &mut bundle,
                default_run.as_deref(),
            )
            .ok();
            let wf_refs: Vec<&std::path::Path> =
                bundle.asset_abs_paths.iter().map(|p| p.as_path()).collect();
            let mut rep_opt = None;
            let matched_run_id: Option<String> = if let Some(ref run_id) = default_run {
                match api.inspect_run(run_id) {
                    Ok(att) if att.paper_uid.eq_ignore_ascii_case(&bundle.paper_uid) => {
                        Some(run_id.clone())
                    }
                    Ok(att) => {
                        // Workspace run points to a different paper; auto-match user's own run on bundle.paper_uid instead of cross-binding!
                        if let Ok(mut runs) = api.list_runs(Some(&bundle.paper_uid), true) {
                            runs.retain(|r| r.paper_uid.eq_ignore_ascii_case(&bundle.paper_uid));
                            runs.sort_by(|a, b| {
                                let a_has_rep = !a.report_id.trim().is_empty();
                                let b_has_rep = !b.report_id.trim().is_empty();
                                b_has_rep
                                    .cmp(&a_has_rep)
                                    .then_with(|| b.started_at.cmp(&a.started_at))
                            });
                            if let Some(m) = runs.first() {
                                Some(m.id.clone())
                            } else {
                                return Err(format!(
                                    "Cross-paper mismatch: active workspace run {} belongs to {}, but report meta.json paperUid is {}",
                                    run_id, att.paper_uid, bundle.paper_uid
                                ));
                            }
                        } else {
                            return Err(format!(
                                "Cross-paper mismatch: active workspace run {} belongs to {}, but report meta.json paperUid is {}",
                                run_id, att.paper_uid, bundle.paper_uid
                            ));
                        }
                    }
                    Err(_) => None,
                }
            } else {
                None
            };
            if let Some(ref run_id) = matched_run_id {
                let submission = api
                    .submit_report_full(
                        run_id,
                        &bundle.report_md,
                        &bundle.synthesized_metrics_json,
                        &wf_refs,
                        None,
                        Some(&bundle.slug),
                        Some(&bundle.meta_raw),
                        None,
                        None,
                    )
                    .map_err(|e| e.to_string())?;
                if let Some(server_login) =
                    crate::gallery_pr::apply_server_mode_attribution(&mut bundle, &submission.report)
                {
                    bound_login = Some(server_login);
                }
                rep_opt = Some(submission);
            }
            let gh_tok = crate::gallery_pr::discover_github_token(
                args.get("githubToken").and_then(|v| v.as_str()),
            )
            .ok_or_else(|| {
                "GitHub token required (`githubToken`, `GITHUB_TOKEN`, or `gh auth login`)"
                    .to_string()
            })?;
            let pr = crate::gallery_pr::submit_github_pull_request(
                &bundle,
                &gh_tok,
                None,
                bound_login.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let preview = if let Some(mut submission) = rep_opt {
                if let Ok(linked) = api.attach_report_pr(
                    &submission.report.id, &bundle.slug, &pr.pr_url, pr.pr_number,
                ) {
                    submission.report = linked;
                }
                let _ = stop_ping_daemon(ws_pair.as_ref().map(|(p, _)| p.as_path()));
                submission.summary()
            } else {
                "No OpenIC preview submitted".to_string()
            };
            Ok(format!(
                "{} · {} PR #{} -> {}",
                preview,
                if pr.updated_existing { "Updated" } else { "Opened" },
                pr.pr_number, pr.pr_url
            ))
        }
        "oic_report_update" => {
            let target_id = args
                .get("reportId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(default_run)
                .ok_or_else(|| "reportId or active workspace run required".to_string())?;
            let report_md = args
                .get("reportMd")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let metrics_json = args
                .get("metricsJson")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let revision_note = args
                .get("revisionNote")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            if let Some(md) = report_md {
                check_clean(md)?;
            }
            if let Some(mj) = metrics_json {
                check_clean(mj)?;
            }
            if let Some(note) = revision_note {
                check_clean(note)?;
            }
            let rep = api
                .update_report(
                    &target_id,
                    report_md,
                    metrics_json,
                    &[],
                    "preserve",
                    revision_note,
                )
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "Updated report {} to v{} on {} ({} waveforms preserved)",
                rep.id,
                rep.revision.max(1),
                rep.paper_uid,
                rep.waveform_urls.len()
            ))
        }
        "oic_report_withdraw" => {
            let report_arg = args
                .get("reportId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(default_run);
            let pr_arg = args
                .get("pr")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let repo_arg = args
                .get("repo")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(gallery_pr::DEFAULT_GALLERY_REPO);
            let reason_arg = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let keep_pr = args
                .get("keepPr")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let pr_only = args
                .get("prOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let keep_branch = args
                .get("keepBranch")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let gh_arg = args
                .get("githubToken")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if let Some(r) = reason_arg {
                check_clean(r)?;
            }

            let inspected = if let Some(ref target) = report_arg {
                api.inspect_report(target).ok()
            } else {
                None
            };

            let resolved_pr: Option<(String, i32)> = if let Some(pr_ref) = pr_arg {
                Some(gallery_pr::parse_pr_ref(pr_ref, repo_arg).map_err(|e| e.to_string())?)
            } else if let Some(ref rep) = inspected {
                if !rep.pr_url.trim().is_empty() {
                    gallery_pr::parse_pr_ref(&rep.pr_url, repo_arg).ok()
                } else if rep.pr_number > 0 {
                    Some((repo_arg.to_string(), rep.pr_number))
                } else {
                    None
                }
            } else {
                None
            };

            let mut parts: Vec<String> = Vec::new();
            if !keep_pr {
                if let Some((pr_repo, pr_num)) = resolved_pr {
                    let gh_tok = gallery_pr::discover_github_token(gh_arg).ok_or_else(|| {
                        format!(
                            "GitHub token required to close PR #{pr_num} on {pr_repo} (set GITHUB_TOKEN, run `gh auth login`, or set keepPr=true)"
                        )
                    })?;
                    let closed = gallery_pr::close_github_pull_request(
                        Some(&pr_repo),
                        pr_num,
                        &gh_tok,
                        reason_arg,
                        !keep_branch,
                    )
                    .map_err(|e| e.to_string())?;
                    parts.push(format!(
                        "Closed PR #{} ({}){}",
                        closed.pr_number,
                        closed.pr_url,
                        if closed.branch_deleted {
                            format!(" & deleted branch {}", closed.deleted_branch)
                        } else {
                            String::new()
                        }
                    ));
                } else if pr_only {
                    return Err("No Pull Request found to close (provide `pr` number/URL)".to_string());
                }
            }

            if !pr_only {
                let target_id = inspected
                    .as_ref()
                    .map(|r| r.id.clone())
                    .or(report_arg)
                    .ok_or_else(|| "reportId or active workspace run required".to_string())?;
                let res = api
                    .withdraw_report(&target_id, reason_arg)
                    .map_err(|e| e.to_string())?;
                parts.push(format!(
                    "Withdrew pending preview {} on {} (unlinked {} run(s))",
                    res.report.id,
                    res.report.paper_uid,
                    res.affected_run_ids.len()
                ));
            } else if let Some(ref rep) = inspected {
                if api.clear_report_pr(&rep.id).is_ok() {
                    parts.push(format!("Detached closed PR from online preview {}", rep.id));
                }
            }

            Ok(parts.join("; "))
        }
        "oic_cli_version" => {
            let apply = args.get("apply").and_then(|v| v.as_bool()).unwrap_or(false);
            let outcome = crate::updater::run_explicit_update(
                &api.base_url,
                !apply,
                false,
                None,
                true,
            )
            .map_err(|e| e.to_string())?;
            if outcome.updated {
                Ok(format!(
                    "Updated oic CLI v{} -> v{} at {}. Restart MCP host or next tool launch will run v{}.",
                    outcome.current_version,
                    outcome.latest_version,
                    outcome
                        .installed_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "oic".to_string()),
                    outcome.latest_version
                ))
            } else if crate::updater::is_newer_version(
                &outcome.latest_version,
                &outcome.current_version,
            ) {
                Ok(format!(
                    "oic CLI update available: current=v{}, latest=v{} (source={}). Call with apply=true or run `oic update`.",
                    outcome.current_version, outcome.latest_version, outcome.source
                ))
            } else {
                Ok(format!(
                    "oic CLI is up to date: v{} (latest=v{}, source={})",
                    outcome.current_version, outcome.latest_version, outcome.source
                ))
            }
        }
        _ => Err(format!("Unknown MCP tool '{name}'")),
    }
}

fn check_clean(text: &str) -> Result<(), String> {
    let v = redact::scan_text("mcp.input", text);
    if v.is_empty() {
        Ok(())
    } else {
        Err(format!("Desensitization blocked sensitive content: {}", v[0].message))
    }
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "oic_plan_show",
            "description": "Read the latest Read-Only Electrical & Module Slot Contract (.oic/PLAN.readonly.md) and contributor share percentages for the current paper.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paperUid": { "type": "string", "description": "Optional paper UID (defaults to active workspace paper)" }
                }
            }
        },
        {
            "name": "oic_plan_claim",
            "description": "Claim an OPEN circuit module slot (S1..S4) in the private team.",
            "inputSchema": {
                "type": "object",
                "required": ["slotId"],
                "properties": {
                    "slotId": { "type": "string", "description": "Module slot ID (e.g. S1, S2, S3, S4)" },
                    "summary": { "type": "string", "description": "Concise redacted plan for this module" }
                }
            }
        },
        {
            "name": "oic_plan_update",
            "description": "Single-Writer update of your own claimed module slot's read-only electrical interface pins and verification status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slotId": { "type": "string" },
                    "status": { "type": "string", "enum": ["solving", "verified", "open"] },
                    "pins": { "type": "object", "additionalProperties": { "type": "string" } },
                    "notes": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_plan_propose",
            "description": "Propose a global electrical boundary adjustment or new module slot for decentralized peer consensus.",
            "inputSchema": {
                "type": "object",
                "required": ["summary"],
                "properties": {
                    "summary": { "type": "string" },
                    "newSlotTitle": { "type": "string" },
                    "interfacePatch": { "type": "object", "additionalProperties": { "type": "string" } }
                }
            }
        },
        {
            "name": "oic_plan_ack",
            "description": "Cast a peer consensus ACK vote on a pending plan proposal.",
            "inputSchema": {
                "type": "object",
                "required": ["proposalId"],
                "properties": {
                    "proposalId": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_plan_phase",
            "description": "Transition the collective squad's real-time coordination phase (aligning, executing, integrating, coordinating_next, blocked, converged).",
            "inputSchema": {
                "type": "object",
                "required": ["phase", "summary"],
                "properties": {
                    "phase": { "type": "string", "enum": ["aligning", "executing", "integrating", "coordinating_next", "blocked", "converged"] },
                    "summary": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_channel_send",
            "description": "Broadcast a desensitized peer review/coordination message to the paper channel (wakes peers via claude/channel & lifecycle hooks).",
            "inputSchema": {
                "type": "object",
                "required": ["message"],
                "properties": {
                    "to": { "type": "string", "description": "Target @github/agent or '*' for room broadcast" },
                    "topic": { "type": "string", "default": "plan-review" },
                    "message": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_run_hook",
            "description": "Optionally record a milestone. Use oic_plan_sync for actual execution progress.",
            "inputSchema": {
                "type": "object",
                "required": ["stage", "summary"],
                "properties": {
                    "stage": { "type": "string", "enum": ["planned", "designed", "simulated", "done", "blocked"] },
                    "summary": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_run_ping",
            "description": "Send a compact liveness ping (r=running, b=blocked, x=offline, job=confirmed active external job, waiting=requires human input, resume=explicit continuation) with an optional brief status note and optional compact plan JSON (.oic/plan.json).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state": { "type": "string", "enum": ["r", "b", "x", "job", "waiting", "resume"], "default": "r" },
                    "note": { "type": "string", "description": "Concise desensitized live status note (<=120 chars)" },
                    "plan": { "type": "object", "description": "Optional compact plan JSON {v:1, g, s:[{i,t,st,p?,m?}]}" }
                }
            }
        },
        {
            "name": "oic_plan_sync",
            "description": "Write/validate compact execution plan (.oic/plan.json) and push progress immediately to OpenIC via compact ping.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "g": { "type": "string", "description": "Concise reproduction goal (<=120 chars)" },
                    "s": {
                        "type": "array",
                        "description": "1..16 compact plan steps: {i, t, st: w|r|d|b|x, p?: 1..99, m?: note}",
                        "items": {
                            "type": "object",
                            "required": ["t", "st"],
                            "properties": {
                                "i": { "type": "string" },
                                "t": { "type": "string" },
                                "st": { "type": "string", "enum": ["w", "r", "d", "b", "x"] },
                                "p": { "type": "integer", "minimum": 0, "maximum": 100 },
                                "m": { "type": "string" }
                            }
                        }
                    },
                    "note": { "type": "string", "description": "Optional brief live status note" }
                }
            }
        },
        {
            "name": "oic_run_done",
            "description": "Close this Agent's run and link the room's shared report. Sync actual steps first with oic_plan_sync. Run closure does not approve a report or complete plan steps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "summary": { "type": "string", "description": "Concise redacted completion summary" }
                }
            }
        },
        {
            "name": "oic_report_init",
            "description": "Initialize a local report bundle directory (<out>/<slug>/{meta.json, report.md, assets/}) from the official OpenIC-Lab/openic-gallery template pre-filled with challenge & run metadata.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paperUid": { "type": "string" },
                    "slug": { "type": "string", "description": "Optional lowercase hyphenated directory slug" },
                    "outDir": { "type": "string", "description": "Optional parent output directory (default ./gallery-report)" },
                    "force": { "type": "boolean" }
                }
            }
        },
        {
            "name": "oic_report_pr",
            "description": "Sync actual steps first with oic_plan_sync. Validate the bundle, submit the preview for review and open or update a gallery PR. Submission leaves plan steps unchanged.",
            "inputSchema": {
                "type": "object",
                "required": ["dir"],
                "properties": {
                    "dir": { "type": "string", "description": "Path to <slug> directory containing meta.json, report.md, and assets/" },
                    "githubToken": { "type": "string", "description": "Optional GitHub token (auto-detects GITHUB_TOKEN / gh auth token if omitted)" }
                }
            }
        },
        {
            "name": "oic_report_update",
            "description": "Revise/update an already-submitted desensitized Markdown design report or quantitative metricsJson while preserving its report permalink and existing waveform figures.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reportId": { "type": "string", "description": "Optional report ID (rep-...) or run ID; defaults to active workspace run" },
                    "reportMd": { "type": "string", "description": "Updated desensitized Markdown report content" },
                    "metricsJson": { "type": "string", "description": "Optional updated metrics JSON string" },
                    "revisionNote": { "type": "string", "description": "Concise summary of what was revised" }
                }
            }
        },
        {
            "name": "oic_report_withdraw",
            "description": "Withdraw a pending online preview while preserving plan progress and/or close its linked GitHub Pull Request on OpenIC-Lab/openic-gallery (cleaning up temporary oic-report/* branch).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reportId": { "type": "string", "description": "Optional report ID (rep-...), gallery slug, or run ID; defaults to active workspace run" },
                    "pr": { "type": "string", "description": "Optional explicit GitHub PR number, #number, or full URL" },
                    "reason": { "type": "string", "description": "Optional concise withdrawal reason" },
                    "keepPr": { "type": "boolean", "description": "If true, withdraw only the OpenIC online preview and keep the GitHub PR open" },
                    "prOnly": { "type": "boolean", "description": "If true, close only the GitHub PR and detach its link while keeping the online preview" },
                    "keepBranch": { "type": "boolean", "description": "If true, keep the temporary oic-report/* head branch on GitHub" },
                    "githubToken": { "type": "string", "description": "Optional GitHub token (auto-detects GITHUB_TOKEN / gh auth token if omitted)" }
                }
            }
        },
        {
            "name": "oic_cli_version",
            "description": "Statelessly check whether a newer oic CLI release is available and optionally apply a SHA-256-verified atomic on-disk upgrade.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "apply": { "type": "boolean", "default": false, "description": "If true, download & atomically upgrade the oic binary on disk when a newer release exists" }
                }
            }
        }
    ])
}
