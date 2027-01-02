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
    find_workspace_run, load_workspace_plan, render_readonly_plan_markdown, stop_ping_daemon,
    write_readonly_plan_markdown, write_workspace_plan,
};
use crate::design;
use crate::report::{self, ReportLinks};
use crate::schematic;
use crate::harness::{
    ensure_plan_sync_accepted, poll_and_sync_workspace, sync_workspace_ping_if_due,
    AGENT_PING_INTERVAL_MS,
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

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LinkInput {
    run_id: Option<String>,
    report_id: Option<String>,
    source_url: String,
    schematic_url: Option<String>,
    layout_url: Option<String>,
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
            let mut expected_hash = String::new();
            if args.get("s").is_some() || args.get("steps").is_some() {
                let steps_val = args.get("s").or_else(|| args.get("steps")).cloned().unwrap_or_else(|| json!([]));
                let goal_val = args.get("g").or_else(|| args.get("goal")).and_then(|v| v.as_str()).unwrap_or("");
                let raw_plan: CompactPlan = serde_json::from_value(json!({
                    "v": 1,
                    "g": goal_val,
                    "s": steps_val,
                }))
                .map_err(|e| format!("invalid compact plan JSON: {e}"))?;
                let (norm, _, hash) = normalize_and_hash_plan(&raw_plan).map_err(|e| e.to_string())?;
                let violations = scan_compact_plan_redaction(&norm);
                if !violations.is_empty() {
                    return Err(format!(
                        "Desensitization blocked sensitive content in plan: {}",
                        violations[0].message
                    ));
                }
                write_workspace_plan(Some(&ws_file), &norm).map_err(|e| e.to_string())?;
                expected_hash = hash;
            } else if let Ok(Some((_, raw_plan))) = load_workspace_plan(Some(&ws_file), None) {
                if let Ok((_, _, hash)) = normalize_and_hash_plan(&raw_plan) {
                    expected_hash = hash;
                }
            }
            let resp = sync_workspace_ping_if_due(api, true, 0, Some("r"), note, None, true)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "No active workspace run".to_string())?;
            ensure_plan_sync_accepted(&expected_hash, &resp).map_err(|e| e.to_string())?;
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
            let dir = report::init_directory(paper.as_deref(), slug, out_dir.as_deref(), force)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "Created {} locally. Check the report and verify publication rights before publishing in your own repository.",
                dir.join("report.md").display()
            ))
        }
        "oic_report_pr" => Err(
            "Gallery PRs are retired. Publish reviewed files in your own public GitHub repository, then use oic_report_submit with sourceUrl.".into()
        ),
        "oic_report_submit" | "oic_report_update" => {
            let input: LinkInput = serde_json::from_value(args.clone())
                .map_err(|_| "Supply a public GitHub permalink in sourceUrl, optional design URLs and the target ID only.".to_string())?;
            let links = ReportLinks {
                source_url: input.source_url,
                schematic_url: input.schematic_url,
                layout_url: input.layout_url,
            };
            if name == "oic_report_update" {
                if input.run_id.is_some() {
                    return Err("Use reportId for revisions".into());
                }
                let report_id = input.report_id.ok_or("reportId required")?;
                let posted = api.update_report(&report_id, &links).map_err(|e| e.to_string())?;
                return Ok(posted.summary());
            }
            if input.report_id.is_some() {
                return Err("Use oic_report_update to revise a report".into());
            }
            let id = input.run_id.or(default_run).ok_or("runId or an active workspace required")?;
            let posted = api.submit_report(&id, &links).map_err(|e| e.to_string())?;
            if let Some((path, _)) = ws_pair.as_ref().filter(|(_, ws)| ws.run_id == id) {
                let _ = stop_ping_daemon(Some(path.as_path()));
            }
            Ok(posted.summary())
        }
        "oic_report_withdraw" => {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase", deny_unknown_fields)]
            struct Withdrawal {
                report_id: Option<String>,
                reason: Option<String>,
            }
            let input: Withdrawal = serde_json::from_value(args.clone())
                .map_err(|_| "Only reportId and reason are accepted. GitHub operations are unavailable.".to_string())?;
            if let Some(reason) = &input.reason {
                check_clean(reason)?;
            }
            let id = input.report_id.or(default_run).ok_or("reportId or an active workspace required")?;
            let result = api.withdraw_report(&id, input.reason.as_deref()).map_err(|e| e.to_string())?;
            Ok(format!("Withdrew {} from OpenIC. GitHub files are unchanged.", result.report.id))
        }
        "oic_design_init" => {
            let root = args
                .get("root")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let res = design::init_design_workspace(design::DesignInitOptions {
                root,
                id: args.get("id").and_then(|v| v.as_str()).map(str::to_string),
                name: args.get("name").and_then(|v| v.as_str()).map(str::to_string),
                kind: args.get("kind").and_then(|v| v.as_str()).map(str::to_string),
                process: args.get("process").and_then(|v| v.as_str()).map(str::to_string),
                license: args.get("license").and_then(|v| v.as_str()).map(str::to_string),
                entry: args.get("entry").and_then(|v| v.as_str()).map(str::to_string),
                mono: args.get("mono").and_then(|v| v.as_bool()).unwrap_or(false),
                with_challenge: args.get("withChallenge").and_then(|v| v.as_bool()).unwrap_or(false),
                solves_challenge: args.get("solvesChallenge").and_then(|v| v.as_str()).map(str::to_string),
                force: args.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
            })
            .map_err(|e| e.to_string())?;
            Ok(serde_json::to_string_pretty(&res).unwrap_or_default())
        }
        "oic_design_check" => {
            let manifest = args
                .get("manifest")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("openic.design.json"));
            let root = args
                .get("root")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let login = api.whoami().ok().map(|u| u.login);
            let (rep, viols) = design::check_design_manifest(&manifest, &root, login.as_deref())
                .map_err(|e| e.to_string())?;
            if !viols.is_empty() {
                return Err(format!("Redaction blocked sensitive content: {}", viols[0].message));
            }
            Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
        }
        "oic_design_publish" => {
            let manifest = args
                .get("manifest")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("openic.design.json"));
            let root = args
                .get("root")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            let allow_dirty = args.get("allowDirty").and_then(|v| v.as_bool()).unwrap_or(false);
            let user = api.whoami().map_err(|e| e.to_string())?;
            let (rep, viols) = design::check_design_manifest(&manifest, &root, Some(&user.login))
                .map_err(|e| e.to_string())?;
            if !viols.is_empty() {
                return Err(format!("Redaction blocked sensitive content: {}", viols[0].message));
            }
            if !rep.passed {
                return Err(format!("Manifest check failed: {}", rep.errors.join("; ")));
            }
            let repo_url = if let Some(explicit) = args
                .get("repoUrl")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                explicit.to_string()
            } else {
                let git = rep
                    .git
                    .as_ref()
                    .ok_or_else(|| "Push to your public GitHub repository first or pass repoUrl".to_string())?;
                if (git.is_dirty || git.head_pushed == Some(false)) && !allow_dirty {
                    return Err("Commit and push reviewed files to GitHub before publishing to ChipHub.".into());
                }
                if !git.owner.eq_ignore_ascii_case(&user.login) && user.role != "admin" {
                    return Err(format!("Repository owner @{} must match authenticated user @{}", git.owner, user.login));
                }
                git.tree_url.clone()
            };
            let manifest_raw = std::fs::read_to_string(&manifest).map_err(|e| e.to_string())?;
            let parsed: Value = serde_json::from_str(manifest_raw.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
            let task_md = parsed
                .get("challenge")
                .and_then(|c| c.get("task"))
                .and_then(Value::as_str)
                .and_then(|rel| std::fs::read_to_string(root.join(rel)).ok());
            let solves = args.get("solvesChallenge").and_then(|v| v.as_str());
            let rec = api
                .publish_chip_hub_design(&repo_url, &manifest_raw, task_md.as_deref(), solves)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "Published {} ({}) -> {}/chiphub?block={}",
                rec.id,
                rec.name,
                api.base_url.trim_end_matches('/'),
                rec.id
            ))
        }
        "oic_design_withdraw" => {
            let id = args
                .get("designId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("designId required")?;
            api.withdraw_chip_hub_design(id).map_err(|e| e.to_string())?;
            Ok(format!("Withdrew {} from OpenIC ChipHub. GitHub repository is unchanged.", id))
        }
        "oic_schematic_spec" => Ok(schematic::SCHEMATIC_SPEC_MARKDOWN.to_string()),
        "oic_schematic_check" => {
            let file = args
                .get("file")
                .and_then(|v| v.as_str())
                .map(std::path::PathBuf::from)
                .ok_or("file path required")?;
            let netlists: Vec<std::path::PathBuf> = args
                .get("netlists")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(std::path::PathBuf::from))
                        .collect()
                })
                .unwrap_or_default();
            let (rep, viols) =
                schematic::check_schematic_json(&file, &netlists).map_err(|e| e.to_string())?;
            if !viols.is_empty() {
                return Err(format!("Redaction blocked sensitive content: {}", viols[0].message));
            }
            Ok(serde_json::to_string_pretty(&rep).unwrap_or_default())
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
            "description": "Create a local Markdown draft (<out>/<slug>/report.md) and assets/ directory. This does not publish files.",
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
            "name": "oic_report_submit",
            "description": "Register published links in the user’s own GitHub repository for OpenIC review. Sync actual plan steps first. No files or GitHub credentials are accepted.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["sourceUrl"],
                "properties": {
                    "runId": { "type": "string", "description": "Defaults to the active workspace run" },
                    "sourceUrl": { "type": "string", "description": "Public https://github.com/<login>/<repo>/blob/<40 lowercase hex SHA>/...md permalink" },
                    "schematicUrl": { "type": "string", "description": "Optional schematic blob or tree link at the same repository and commit" },
                    "layoutUrl": { "type": "string", "description": "Optional layout blob or tree link at the same repository and commit" }
                }
            }
        },
        {
            "name": "oic_report_update",
            "description": "The publisher replaces all links for a report. Omitted design links are removed. Changed links require fresh review.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["reportId", "sourceUrl"],
                "properties": {
                    "reportId": { "type": "string", "description": "OpenIC report ID (rep-...)" },
                    "sourceUrl": { "type": "string", "description": "Public GitHub Markdown permalink pinned to a full commit SHA" },
                    "schematicUrl": { "type": "string", "description": "Optional schematic URL at the same repository and commit" },
                    "layoutUrl": { "type": "string", "description": "Optional layout URL at the same repository and commit" }
                }
            }
        },
        {
            "name": "oic_report_withdraw",
            "description": "Withdraw from OpenIC only. The repository files and synced plan remain unchanged.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "reportId": { "type": "string", "description": "OpenIC report ID or run ID. Defaults to the active workspace run" },
                    "reason": { "type": "string", "description": "Optional concise withdrawal reason" }
                }
            }
        },
        {
            "name": "oic_design_init",
            "description": "Scan a local open-source IC project directory and scaffold a ChipHub V2 openic.design.json (and optional .openic/challenge template). Works independently of leaderboard runs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "root": { "type": "string", "default": "." },
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "kind": { "type": "string", "enum": ["analog", "mixed", "digital", "rf", "memory", "stdcell", "photonics"] },
                    "process": { "type": "string" },
                    "license": { "type": "string" },
                    "entry": { "type": "string" },
                    "mono": { "type": "boolean" },
                    "withChallenge": { "type": "boolean" },
                    "solvesChallenge": { "type": "string" },
                    "force": { "type": "boolean" }
                }
            }
        },
        {
            "name": "oic_design_check",
            "description": "Validate openic.design.json offline (V2 schema, DAG hierarchy, exact-case files, zero symlinks/LFS, commercial PDK redaction, Git push readiness).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string", "default": "openic.design.json" },
                    "root": { "type": "string", "default": "." }
                }
            }
        },
        {
            "name": "oic_design_publish",
            "description": "Publish or update a verified, pushed GitHub open-source IC project on OpenIC ChipHub. Requires user confirmation before pushing to GitHub; never requests GitHub credentials.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string", "default": "openic.design.json" },
                    "root": { "type": "string", "default": "." },
                    "repoUrl": { "type": "string", "description": "Optional explicit https://github.com/<login>/<repo>/tree/<40-sha>[/<subpath>] URL (auto-inferred from git when omitted)" },
                    "solvesChallenge": { "type": "string" },
                    "allowDirty": { "type": "boolean" }
                }
            }
        },
        {
            "name": "oic_design_withdraw",
            "description": "Withdraw a published design from ChipHub only; the GitHub repository remains unchanged.",
            "inputSchema": {
                "type": "object",
                "required": ["designId"],
                "properties": {
                    "designId": { "type": "string" }
                }
            }
        },
        {
            "name": "oic_schematic_spec",
            "description": "Return the official OpenIC ChipViewer Schematic JSON (*.sch.json) specification and Virtuoso analog/mixed-signal drawing rules so you can synthesize interactive schematics directly from SPICE/Spectre netlists.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "oic_schematic_check",
            "description": "Validate a generated ChipViewer schematic JSON (*.sch.json) locally for TedBrain DbLoadPayload integrity, embedded pdkStyle, hierarchical openicHitBoxes, zero commercial PDK leaks, and subcircuit coverage against source netlists.",
            "inputSchema": {
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": { "type": "string" },
                    "netlists": { "type": "array", "items": { "type": "string" } }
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

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn link_tools_reject_legacy_upload_and_pr_arguments() {
        let tools = mcp_tool_definitions();
        let defs = tools.as_array().unwrap();
        assert!(defs.iter().any(|v| v["name"] == "oic_report_submit"));
        assert!(!defs.iter().any(|v| v["name"] == "oic_report_pr"));
        for field in ["reportMd", "dir", "githubToken", "metricsJson", "waveformUrls"] {
            let mut arg = json!({"sourceUrl":"https://github.com/a/b/blob/main/report.md"});
            arg[field] = json!("redacted");
            assert!(serde_json::from_value::<LinkInput>(arg).is_err());
        }
    }
}
