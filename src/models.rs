use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    pub metrics: AttemptMetrics,
    #[serde(default)]
    pub hook_events: Vec<HookEventRecord>,
    #[serde(default)]
    pub recent_logs: Vec<String>,
    pub started_at: i64,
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
    pub achieved_specs: Vec<PaperSpecMetric>,
    pub report_md: String,
    pub waveform_urls: Vec<String>,
    pub disclaimer_version: String,
    pub submitted_at: i64,
}
