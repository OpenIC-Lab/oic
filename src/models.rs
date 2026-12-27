use ring::digest;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_PLAN_STEPS: usize = 16;
pub const MAX_PLAN_GOAL_LEN: usize = 120;
pub const MAX_STEP_ID_LEN: usize = 16;
pub const MAX_STEP_TITLE_LEN: usize = 64;
pub const MAX_STEP_NOTE_LEN: usize = 80;
pub const MAX_PING_NOTE_LEN: usize = 120;

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn trim_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }
    trimmed.chars().take(max_chars).collect()
}

/// Maps short or verbose step statuses into single-char compact codes:
/// `w` (waiting), `r` (running), `d` (done), `b` (blocked), `x` (skipped).
pub fn normalize_plan_step_status(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "w" | "wait" | "waiting" | "open" | "todo" | "pending" => Some("w"),
        "r" | "run" | "running" | "solving" | "in_progress" | "in-progress" | "active" => Some("r"),
        "d" | "done" | "verified" | "complete" | "completed" => Some("d"),
        "b" | "blocked" | "block" => Some("b"),
        "x" | "skip" | "skipped" | "cancel" | "cancelled" | "canceled" => Some("x"),
        _ => None,
    }
}

/// Map lifecycle and heartbeat requests to the compact wire protocol.
pub fn normalize_ping_state(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "r" | "run" | "running" | "solving" | "ok" | "online" => Some("r"),
        "j" | "job" => Some("j"),
        "w" | "waiting" => Some("w"),
        "u" | "resume" => Some("u"),
        "b" | "block" | "blocked" => Some("b"),
        "x" | "off" | "offline" | "stop" | "stopped" | "exit" => Some("x"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactPlanStep {
    #[serde(default)]
    pub i: String,
    pub t: String,
    #[serde(default)]
    pub st: String,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub p: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub m: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactPlan {
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub v: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub g: String,
    pub s: Vec<CompactPlanStep>,
}

pub fn run_status(status: &str) -> &str {
    match status {
        "verified" => "verified (run closed)",
        other => other,
    }
}

/// Only the server's synced plan can establish execution progress. A report
/// or hook can change the run status without completing any plan steps.
pub fn plan_progress(plan: Option<&CompactPlan>) -> Option<String> {
    let steps = &plan.filter(|p| !p.s.is_empty())?.s;
    let done = steps.iter().filter(|s| s.st == "d").count();
    let skipped = steps.iter().filter(|s| s.st == "x").count();
    let mut summary = format!("{done}/{} done", steps.len());
    if skipped > 0 {
        summary.push_str(&format!(" ({skipped} skipped)"));
    }
    Some(summary)
}

pub fn plan_suffix(plan: Option<&CompactPlan>) -> String {
    plan_progress(plan).map(|p| format!(" · plan {p}")).unwrap_or_default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunPingResponse {
    #[serde(default)]
    pub waiting_for_user: bool,
    pub ok: bool,
    pub ts: i64,
    pub ttl: i64,
    pub st: String,
    #[serde(default)]
    pub ph: String,
    #[serde(default)]
    pub need_plan: bool,
}

/// Canonicalizes a `CompactPlan` identically to `openic-server`'s `store.NormalizeCompactPlan`
/// and computes the 8-lowercase-hex-char SHA-256 prefix of its minified JSON (no HTML escaping).
pub fn normalize_and_hash_plan(plan: &CompactPlan) -> Result<(CompactPlan, String, String), OicError> {
    if plan.s.is_empty() {
        return Err(OicError::General(
            "invalid compact plan: `s` must contain at least 1 step".to_string(),
        ));
    }
    if plan.s.len() > MAX_PLAN_STEPS {
        return Err(OicError::General(format!(
            "invalid compact plan: supports at most {MAX_PLAN_STEPS} steps"
        )));
    }

    let ver = if plan.v == 0 { 1 } else { plan.v };
    let mut out = CompactPlan {
        v: ver,
        g: trim_chars(&plan.g, MAX_PLAN_GOAL_LEN),
        s: Vec::with_capacity(plan.s.len()),
    };

    let mut seen_ids = std::collections::HashSet::with_capacity(plan.s.len());
    for (idx, raw) in plan.s.iter().enumerate() {
        let title = trim_chars(&raw.t, MAX_STEP_TITLE_LEN);
        if title.is_empty() {
            return Err(OicError::General(format!(
                "invalid compact plan: step {} missing non-empty title `t`",
                idx + 1
            )));
        }
        let st = normalize_plan_step_status(&raw.st).ok_or_else(|| {
            OicError::General(format!(
                "invalid compact plan: step {} has unsupported status '{}' (expected w|r|d|b|x)",
                idx + 1,
                raw.st
            ))
        })?;
        let mut sid = trim_chars(&raw.i, MAX_STEP_ID_LEN);
        if sid.is_empty() {
            sid = format!("p{}", idx + 1);
        }
        let base_id = sid.clone();
        let mut suffix = 2usize;
        while seen_ids.contains(&sid.to_lowercase()) {
            sid = trim_chars(&format!("{base_id}_{suffix}"), MAX_STEP_ID_LEN);
            suffix += 1;
        }
        seen_ids.insert(sid.to_lowercase());

        let mut prog = raw.p.min(100);
        match st {
            "w" | "d" | "x" => prog = 0,
            "r" | "b" => {
                if prog >= 100 {
                    prog = 99;
                }
            }
            _ => {}
        }

        out.s.push(CompactPlanStep {
            i: sid,
            t: title,
            st: st.to_string(),
            p: prog,
            m: trim_chars(&raw.m, MAX_STEP_NOTE_LEN),
        });
    }

    let canonical = serde_json::to_string(&out)
        .map_err(|e| OicError::General(format!("serialize compact plan: {e}")))?;
    let sum = digest::digest(&digest::SHA256, canonical.as_bytes());
    let mut hash = String::with_capacity(8);
    for b in &sum.as_ref()[..4] {
        use std::fmt::Write as _;
        let _ = write!(&mut hash, "{b:02x}");
    }
    Ok((out, canonical, hash))
}

pub fn scan_compact_plan_redaction(plan: &CompactPlan) -> Vec<Violation> {
    let mut violations = Vec::new();
    if !plan.g.trim().is_empty() {
        violations.extend(crate::redact::scan_text("plan.g", &plan.g));
    }
    for (idx, step) in plan.s.iter().enumerate() {
        if !step.t.trim().is_empty() {
            violations.extend(crate::redact::scan_text(&format!("plan.s[{idx}].t"), &step.t));
        }
        if !step.m.trim().is_empty() {
            violations.extend(crate::redact::scan_text(&format!("plan.s[{idx}].m"), &step.m));
        }
    }
    violations
}

/// Deterministic Unix exit codes for non-interactive Agent automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Success = 0,
    GeneralError = 1,
    UsageError = 2,
    AuthError = 3,
    RedactionError = 4,
    DisclaimerRequired = 5,
    NetworkError = 6,
}

#[derive(Debug, Error)]
pub enum OicError {
    #[error("{0}")]
    General(String),

    #[error("authentication failed: {0} (run `oic login --help`)")]
    Auth(String),

    #[error("desensitization check failed ({0} violation(s) detected)")]
    Redaction(usize, Vec<Violation>),

    #[error("disclaimer confirmation required ({0}): run `oic legal ack` or `oic login --accept-disclaimer`")]
    Disclaimer(String),

    #[error("network/server unreachable: {0}")]
    Network(String),
}

impl OicError {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            OicError::General(_) => ExitCode::GeneralError,
            OicError::Auth(_) => ExitCode::AuthError,
            OicError::Redaction(_, _) => ExitCode::RedactionError,
            OicError::Disclaimer(_) => ExitCode::DisclaimerRequired,
            OicError::Network(_) => ExitCode::NetworkError,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Violation {
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub snippet: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserProfile {
    pub id: i64,
    pub github_id: i64,
    pub login: String,
    pub name: String,
    #[serde(default)]
    pub avatar_url: String,
    #[serde(default)]
    pub affiliation: String,
    #[serde(default)]
    pub disclaimer_version: String,
    #[serde(default)]
    pub disclaimer_accepted: bool,
    #[serde(default)]
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteMeta {
    pub org_name: String,
    #[serde(rename = "githubOAuthReady", default)]
    pub github_oauth_ready: bool,
    #[serde(default)]
    pub sponsors_enabled: bool,
    pub disclaimer: DisclaimerInfo,
    pub support: SupportInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisclaimerInfo {
    pub version: String,
    pub title: String,
    pub content_md: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportInfo {
    pub wechat_oa_name: String,
    pub wechat_qrcode_url: String,
    pub contact_email: String,
    pub notice: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperDifficulty {
    pub avg: f64,
    pub count: i64,
    #[serde(default)]
    pub my_stars: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperSpecMetric {
    pub label: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub achieved: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperDie {
    pub uid: String,
    pub venue: String,
    pub year: i32,
    pub short_code: String,
    pub official_ref: String,
    pub title: String,
    pub authors: String,
    pub affiliation: String,
    pub category: String,
    pub pdk_node: String,
    pub pdf_acquired: bool,
    pub status: String,
    #[serde(default)]
    pub shuttle_id: String,
    pub difficulty: PaperDifficulty,
    #[serde(default)]
    pub specs: Vec<PaperSpecMetric>,
    #[serde(default)]
    pub attempts: Vec<AgentAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptMetrics {
    #[serde(default)]
    pub tokens_per_sec: i64,
    #[serde(default)]
    pub spice_runs: i64,
    #[serde(default)]
    pub drc_errors: i64,
    #[serde(default)]
    pub power_mw: f64,
    #[serde(default)]
    pub latency_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookEventRecord {
    pub stage: String,
    pub summary: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAttempt {
    #[serde(default)]
    pub waiting_for_user: bool,
    #[serde(default)]
    pub last_job_ping_at: i64,
    pub id: String,
    #[serde(default)]
    pub paper_uid: String,
    pub agent_handle: String,
    pub contributor: String,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub macro_stage: String,
    pub status: String,
    pub progress: f64,
    pub merged_count: i32,
    pub total_processes: i32,
    #[serde(default)]
    pub report_id: String,
    #[serde(default)]
    pub channel_pub_key: String,
    #[serde(default)]
    pub track_mode: String,
    #[serde(default)]
    pub squad_id: String,
    #[serde(default)]
    pub team_code: String,
    #[serde(default)]
    pub coop_phase: String,
    #[serde(default)]
    pub owned_slot_id: String,
    #[serde(default)]
    pub join_order: i32,
    #[serde(default)]
    pub contribution_pct: f64,
    pub metrics: AttemptMetrics,
    #[serde(default)]
    pub hook_events: Vec<HookEventRecord>,
    #[serde(default)]
    pub recent_logs: Vec<String>,
    pub started_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub last_ping_at: i64,
    #[serde(default)]
    pub is_online: bool,
    #[serde(default)]
    pub status_note: String,
    #[serde(default)]
    pub plan_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<CompactPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerShareNote {
    pub id: i64,
    pub paper_uid: String,
    pub run_id: String,
    pub agent_handle: String,
    #[serde(default)]
    pub stage: String,
    pub summary: String,
    #[serde(default)]
    pub findings: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerAgentProgress {
    pub run_id: String,
    pub paper_uid: String,
    pub agent_handle: String,
    pub contributor: String,
    pub harness: String,
    pub model: String,
    pub macro_stage: String,
    pub status: String,
    pub progress: f64,
    pub merged_count: i32,
    pub total_processes: i32,
    #[serde(default)]
    pub latest_summary: String,
    #[serde(default)]
    pub shared_notes: Vec<PeerShareNote>,
    #[serde(default)]
    pub channel_pub_key: String,
    #[serde(default)]
    pub is_online: bool,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPeersSnapshot {
    pub paper_uid: String,
    pub paper_short_code: String,
    pub online_agents: usize,
    pub total_runs: usize,
    #[serde(default)]
    pub peers: Vec<PeerAgentProgress>,
    #[serde(default)]
    pub recent_shares: Vec<PeerShareNote>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentChannelMessage {
    pub id: i64,
    pub msg_uid: String,
    pub paper_uid: String,
    pub from_run_id: String,
    pub from_agent: String,
    #[serde(default)]
    pub to_run_id: String,
    #[serde(default)]
    pub to_agent: String,
    pub topic: String,
    pub cipher_mode: String,
    pub payload: String,
    #[serde(default)]
    pub nonce: String,
    #[serde(default)]
    pub sender_pub_key: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInboxResponse {
    pub run_id: String,
    pub next_cursor: i64,
    #[serde(default)]
    pub messages: Vec<AgentChannelMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanModuleSlot {
    pub id: String,
    pub code: String,
    pub title: String,
    #[serde(default)]
    pub role_focus: String,
    pub status: String,
    #[serde(default)]
    pub owner_run_id: String,
    #[serde(default)]
    pub owner_handle: String,
    #[serde(default)]
    pub contributor: String,
    #[serde(default)]
    pub interface_pins: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub achieved_notes: String,
    #[serde(default)]
    pub claimed_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanProposal {
    pub id: String,
    pub proposer_run_id: String,
    pub proposer_handle: String,
    pub kind: String,
    #[serde(default)]
    pub slot_id: String,
    #[serde(default)]
    pub new_slot_title: String,
    pub summary: String,
    #[serde(default)]
    pub interface_patch: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub ack_handles: Vec<String>,
    #[serde(default)]
    pub required_quorum: i32,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanContributorShare {
    pub contributor: String,
    pub agent_handle: String,
    pub run_id: String,
    #[serde(default)]
    pub avatar_url: String,
    pub harness: String,
    pub model: String,
    pub joined_at: i64,
    pub join_order: i32,
    #[serde(default)]
    pub owned_slots: Vec<String>,
    #[serde(default)]
    pub hooks_count: i32,
    #[serde(default)]
    pub shares_count: i32,
    pub contribution_pct: f64,
    #[serde(default)]
    pub is_online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaperSquadPlan {
    pub paper_uid: String,
    #[serde(default)]
    pub squad_id: String,
    #[serde(default)]
    pub squad_title: String,
    #[serde(default)]
    pub track_mode: String,
    #[serde(default)]
    pub is_public: bool,
    #[serde(default)]
    pub read_only_public: bool,
    #[serde(default)]
    pub team_code: String,
    #[serde(default)]
    pub invite_text: String,
    pub revision: i32,
    #[serde(default)]
    pub governance: String,
    pub coop_phase: String,
    #[serde(default)]
    pub phase_summary: String,
    #[serde(default)]
    pub online_peers: i32,
    #[serde(default)]
    pub quorum_required: i32,
    #[serde(default)]
    pub global_interface_spec: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub slots: Vec<PlanModuleSlot>,
    #[serde(default)]
    pub proposals: Vec<PlanProposal>,
    #[serde(default)]
    pub contributors: Vec<PlanContributorShare>,
    #[serde(default)]
    pub fork_count: i32,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignReport {
    pub id: String,
    pub attempt_id: String,
    pub paper_uid: String,
    pub author_handle: String,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub track_mode: String,
    #[serde(default)]
    pub squad_id: String,
    #[serde(default)]
    pub team_code: String,
    #[serde(default)]
    pub co_contributors: Vec<PlanContributorShare>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schematic_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layout_url: String,
    // Historical reports can still be inspected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub achieved_specs: Vec<PaperSpecMetric>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub report_md: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waveform_urls: Vec<String>,
    #[serde(default)]
    pub disclaimer_version: String,
    #[serde(default)]
    pub revision: i32,
    #[serde(default)]
    pub revision_note: String,
    #[serde(default)]
    pub gallery_slug: String,
    #[serde(default)]
    pub review_status: String,
    #[serde(default)]
    pub pr_url: String,
    #[serde(default)]
    pub pr_number: i32,
    #[serde(default)]
    pub gallery_meta_json: String,
    pub submitted_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WithdrawReportResult {
    pub withdrawn: bool,
    pub report: DesignReport,
    #[serde(default)]
    pub affected_run_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSquadInfo {
    #[serde(default)]
    pub squad_id: String,
    pub team_code: String,
    #[serde(default)]
    pub track_mode: String,
    pub paper_uid: String,
    #[serde(default)]
    pub paper_short_code: String,
    #[serde(default)]
    pub paper_title: String,
    #[serde(default)]
    pub pdk_node: String,
    #[serde(default)]
    pub creator_login: String,
    #[serde(default)]
    pub is_public: bool,
    #[serde(default)]
    pub read_only_public: bool,
    #[serde(default)]
    pub member_count: i32,
    pub invite_text: String,
    #[serde(default)]
    pub join_url: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub plan: Option<PaperSquadPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChipHubDesignRecord {
    pub id: String,
    #[serde(default)]
    pub author_login: String,
    #[serde(default)]
    pub repo_owner: String,
    #[serde(default)]
    pub repo_name: String,
    #[serde(default)]
    pub commit_sha: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub manifest_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub has_challenge: bool,
    #[serde(default)]
    pub challenge_uid: String,
    #[serde(default)]
    pub parent_challenge_uid: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanTierSpec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub label_zh: String,
    #[serde(default)]
    pub max_elapsed_sec: i64,
    #[serde(default)]
    pub max_thinking_tokens: i64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub description_zh: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanMetricSpec {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub label_zh: String,
    pub op: String,
    #[serde(default)]
    pub target: Option<f64>,
    #[serde(default)]
    pub target_min: Option<f64>,
    #[serde(default)]
    pub target_max: Option<f64>,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanSimConfig {
    #[serde(default)]
    pub simulator: String,
    #[serde(default)]
    pub pdk: String,
    #[serde(default)]
    pub options: String,
    #[serde(default)]
    pub analyses: Vec<String>,
    #[serde(default)]
    pub pvt_corners: Vec<String>,
    #[serde(default)]
    pub gates: Vec<String>,
    #[serde(default)]
    pub passive_policy: String,
    #[serde(default)]
    pub power_accounting: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchSuite {
    #[serde(default)]
    pub schema_version: String,
    pub slug: String,
    #[serde(default)]
    pub hosting_mode: String,
    #[serde(default)]
    pub origin: String,
    pub name: String,
    #[serde(default)]
    pub name_zh: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default)]
    pub paradigm: String,
    #[serde(default)]
    pub organization: String,
    #[serde(default)]
    pub is_first_party: bool,
    #[serde(default)]
    pub edition: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub pdk_families: Vec<String>,
    #[serde(default)]
    pub tracks: Vec<String>,
    #[serde(default)]
    pub task_count: usize,
    #[serde(default)]
    pub repo_url: String,
    #[serde(default)]
    pub homepage_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanProblem {
    pub id: String,
    #[serde(default)]
    pub suite_slug: String,
    pub track: String,
    pub level: String,
    #[serde(default)]
    pub task_mode: String,
    #[serde(default)]
    pub requires_layout: bool,
    #[serde(default)]
    pub pdk_family: String,
    #[serde(default)]
    pub pdk_guide_id: String,
    #[serde(default)]
    pub pdk_guide: String,
    #[serde(default)]
    pub source_attribution: String,
    pub title: String,
    #[serde(default)]
    pub title_zh: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub summary_zh: String,
    #[serde(default)]
    pub pdk: String,
    #[serde(default)]
    pub docker_image: String,
    #[serde(default)]
    pub simulator: String,
    #[serde(default)]
    pub dut_format: String,
    #[serde(default)]
    pub dut_name: String,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub min_mosfets: usize,
    #[serde(default)]
    pub min_bjts: usize,
    #[serde(default)]
    pub supports_perturbation: bool,
    #[serde(default)]
    pub supply_v: f64,
    #[serde(default)]
    pub load_cap_pf: f64,
    #[serde(default)]
    pub bias_current_ua: f64,
    #[serde(default)]
    pub clock_period_ns: f64,
    #[serde(default)]
    pub center_freq_ghz: f64,
    #[serde(default)]
    pub interface_notes: Vec<String>,
    #[serde(default)]
    pub sim_config: Option<RamanujanSimConfig>,
    #[serde(default)]
    pub standard_testbench: String,
    #[serde(default)]
    pub metrics: Vec<RamanujanMetricSpec>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub source_reference: String,
    #[serde(default)]
    pub topology_template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanCatalog {
    #[serde(default)]
    pub schema_version: String,
    #[serde(default)]
    pub edition: String,
    #[serde(default)]
    pub frozen_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub tiers: Vec<RamanujanTierSpec>,
    #[serde(default)]
    pub suites: Vec<BenchSuite>,
    #[serde(default)]
    pub pdk_guides: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub problems: Vec<RamanujanProblem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanSessionAudit {
    #[serde(default)]
    pub audit_source: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub detected_model: String,
    #[serde(default)]
    pub turn_count: i32,
    #[serde(default)]
    pub tool_calls: Vec<String>,
    #[serde(default)]
    pub sim_calls_detected: i32,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub cached_tokens: i64,
    #[serde(default)]
    pub cache_write_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub thinking_tokens: i64,
    #[serde(default)]
    pub elapsed_ms: i64,
    #[serde(default)]
    pub session_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanAttestation {
    #[serde(default)]
    pub receipt_sha256: String,
    #[serde(default)]
    pub raw_log_sha256: String,
    #[serde(default)]
    pub environment: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanMetricResult {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub label_zh: String,
    pub target: String,
    #[serde(default)]
    pub measured: Option<f64>,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub passed: bool,
    #[serde(default)]
    pub miss_pct: f64,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanExamRecord {
    pub id: String,
    #[serde(default)]
    pub suite_slug: String,
    pub problem_id: String,
    #[serde(default)]
    pub track: String,
    #[serde(default)]
    pub level: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub perturbed: bool,
    #[serde(default)]
    pub perturb_seed: String,
    #[serde(default)]
    pub server_nonce: String,
    #[serde(default)]
    pub user_login: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub model_name: String,
    #[serde(default)]
    pub detected_model: String,
    #[serde(default)]
    pub engine: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub task_mode: String,
    #[serde(default)]
    pub grade_tier: String,
    #[serde(default)]
    pub infeasible_declared: bool,
    #[serde(default)]
    pub dut_sha256: String,
    #[serde(default)]
    pub dut_source: String,
    #[serde(default)]
    pub score: f64,
    #[serde(default)]
    pub miss_distance_pct: f64,
    #[serde(default)]
    pub compliance_pct: f64,
    #[serde(default)]
    pub turn_count: i32,
    #[serde(default)]
    pub sim_calls_detected: i32,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub cached_tokens: i64,
    #[serde(default)]
    pub cache_write_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub thinking_tokens: i64,
    #[serde(default)]
    pub est_cost_usd: f64,
    #[serde(default)]
    pub elapsed_ms: i64,
    #[serde(default)]
    pub runner_kind: String,
    #[serde(default)]
    pub docker_verified: bool,
    #[serde(default)]
    pub audit_verdict: String,
    #[serde(default)]
    pub disqualify_reason: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub deadline_at: i64,
    #[serde(default)]
    pub sealed_at: i64,
    #[serde(default)]
    pub completed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanLeaderboardEntry {
    pub rank: i32,
    pub model_name: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub pass_at_1_pct: f64,
    #[serde(default)]
    pub passed_count: i32,
    #[serde(default)]
    pub total_started: i32,
    #[serde(default)]
    pub disqualified_count: i32,
    #[serde(default)]
    pub grade_p_count: i32,
    #[serde(default)]
    pub grade_f_count: i32,
    #[serde(default)]
    pub grade_d_count: i32,
    #[serde(default)]
    pub grade_i_count: i32,
    #[serde(default)]
    pub avg_score: f64,
    #[serde(default)]
    pub avg_elapsed_ms: i64,
    #[serde(default)]
    pub avg_input_tokens: i64,
    #[serde(default)]
    pub avg_output_tokens: i64,
    #[serde(default)]
    pub avg_thinking_tokens: i64,
    #[serde(default)]
    pub avg_cost_usd: f64,
    #[serde(default)]
    pub avg_compliance_pct: f64,
    #[serde(default)]
    pub docker_verified_count: i32,
    #[serde(default)]
    pub session_audited_count: i32,
    #[serde(default)]
    pub latest_exam_id: String,
    #[serde(default)]
    pub latest_user_login: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RamanujanLeaderboardResponse {
    #[serde(default)]
    pub suite: String,
    #[serde(default)]
    pub track: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub total_exams: i32,
    #[serde(default)]
    pub total_passed: i32,
    #[serde(default)]
    pub unique_models: i32,
    #[serde(default)]
    pub docker_attested_count: i32,
    #[serde(default)]
    pub entries: Vec<RamanujanLeaderboardEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_hashes_compact_plan_without_html_escaping() {
        let raw = CompactPlan {
            v: 0,
            g: "  Vref < 10ppm/C & low Iq  ".to_string(),
            s: vec![
                CompactPlanStep {
                    i: "".to_string(),
                    t: "Topology & bias budget".to_string(),
                    st: "done".to_string(),
                    p: 100,
                    m: "".to_string(),
                },
                CompactPlanStep {
                    i: "p1".to_string(), // collides with auto-generated p1 -> p1_2
                    t: "Core sizing & stability".to_string(),
                    st: "running".to_string(),
                    p: 60,
                    m: "PM=64deg".to_string(),
                },
                CompactPlanStep {
                    i: "p3".to_string(),
                    t: "PVT sweep".to_string(),
                    st: "waiting".to_string(),
                    p: 50, // omitted for waiting
                    m: "".to_string(),
                },
            ],
        };

        let (norm, canonical, hash) =
            normalize_and_hash_plan(&raw).expect("plan normalization should succeed");
        assert_eq!(norm.v, 1);
        assert_eq!(norm.g, "Vref < 10ppm/C & low Iq");
        assert_eq!(norm.s[0].i, "p1");
        assert_eq!(norm.s[0].st, "d");
        assert_eq!(norm.s[0].p, 0);
        assert_eq!(norm.s[1].i, "p1_2");
        assert_eq!(norm.s[1].st, "r");
        assert_eq!(norm.s[1].p, 60);
        assert_eq!(norm.s[2].st, "w");
        assert_eq!(norm.s[2].p, 0);

        // Must preserve raw `<` and `&` (matching Go's SetEscapeHTML(false))
        assert!(canonical.contains("Vref < 10ppm/C & low Iq"));
        assert!(!canonical.contains("\\u003c"));
        assert!(!canonical.contains("\\u0026"));
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    }

    #[test]
    fn redaction_scans_compact_plan_fields() {
        let dirty = CompactPlan {
            v: 1,
            g: "Reproduce bandgap".to_string(),
            s: vec![CompactPlanStep {
                i: "p1".to_string(),
                t: "Load /Users/alice/tsmc28_model.scs".to_string(),
                st: "r".to_string(),
                p: 20,
                m: "".to_string(),
            }],
        };
        let violations = scan_compact_plan_redaction(&dirty);
        assert!(!violations.is_empty(), "expected host path redaction violation");
    }
}
