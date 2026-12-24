use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static WARNED_OUTDATED_VERSION: AtomicBool = AtomicBool::new(false);

fn maybe_warn_outdated_cli(latest_header: Option<&str>) {
    let latest = match latest_header.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => v.trim_start_matches('v'),
        None => return,
    };
    let current = env!("CARGO_PKG_VERSION");
    if !crate::updater::is_newer_version(latest, current) {
        return;
    }
    if WARNED_OUTDATED_VERSION
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    eprintln!(
        "[oic] 检测到新版本 v{latest}（当前 v{current}），请运行 `oic update` 自动更新（任务认领与 MCP 启动时会自动检查更新）。"
    );
}

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::models::{
    AgentAttempt, AgentChannelMessage, ChannelInboxResponse, CompactPlan, DesignReport, OicError,
    PaperDie, PaperDifficulty, PaperSquadPlan, PeerShareNote, RunPingResponse, SiteMeta,
    TaskPeersSnapshot, TeamSquadInfo, UserProfile, Violation,
};
use crate::telemetry;
use crate::report::ReportLinks;

fn private_team(info: TeamSquadInfo) -> Result<TeamSquadInfo, OicError> {
    if info.is_public || info.track_mode != "team" || !info.squad_id.starts_with("sq-")
        || info.team_code.len() != 16 || !info.team_code.bytes().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(OicError::General("Public rooms and old short invitations are closed. Ask the team creator for a new private invite.".into()));
    }
    Ok(info)
}

const FLOW_HEADER_NAME: &str = "X-OpenIC-Flow";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiErrorEnvelope {
    #[serde(default)]
    code: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    disclaimer_version: String,
    #[serde(default)]
    violations: Vec<Violation>,
}

// Project only the plan from the POST response. A workspace can point to
// another run and older servers may omit the attempt or only send stage counts.
#[derive(Deserialize)]
struct SubmissionAttempt {
    plan: Option<CompactPlan>,
}

#[derive(Deserialize)]
pub struct ReportSubmission {
    pub report: DesignReport,
    #[serde(default)]
    updated: bool,
    attempt: Option<SubmissionAttempt>,
}

impl ReportSubmission {
    pub fn summary(&self) -> String {
        let action = if self.updated { "Updated" } else { "Submitted" };
        let report = &self.report;
        let mut msg = format!("{action} report {} (v{})", report.id, report.revision.max(1));
        let review = report.review_status.trim();
        if !review.is_empty() {
            msg.push_str(&format!(" · review={review}"));
        }
        let plan = self.attempt.as_ref().and_then(|a| a.plan.as_ref());
        msg.push_str(&crate::models::plan_suffix(plan));
        msg
    }
}

fn validate_link_id(id: &str, prefix: &str) -> Result<(), OicError> {
    if !id.starts_with(prefix) || id.len() <= prefix.len() || id.len() > 128
        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(OicError::General("Invalid OpenIC run or report ID".into()));
    }
    Ok(())
}

// A submission may carry only the target run ID and the three explicit URLs.
// The revision uses its report ID in the request path and replaces all URLs.
fn report_link_payload(run: Option<&str>, links: &ReportLinks) -> Result<serde_json::Value, OicError> {
    links.validate()?;
    let mut payload = json!(links);
    if let Some(id) = run {
        validate_link_id(id, "run-")?;
        payload["runId"] = json!(id);
    }
    Ok(payload)
}

pub struct ApiClient {
    http: Client,
    pub base_url: String,
    pub token: Option<String>,
    flow_token: RefCell<Option<String>>,
}

impl ApiClient {
    pub fn new(base_url: String, token: Option<String>) -> Result<Self, OicError> {
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
            .default_headers(telemetry::build_default_headers())
            .build()
            .map_err(|e| OicError::General(format!("failed to initialize HTTP client: {e}")))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            flow_token: RefCell::new(None),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn auth_header(&self) -> Result<String, OicError> {
        let tok = self
            .token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| OicError::Auth("no active session token configured".to_string()))?;
        Ok(format!("Bearer {}", tok.trim()))
    }

    fn ensure_flow_token(&self) -> Result<String, OicError> {
        if let Some(existing) = self.flow_token.borrow().clone() {
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let resp = self
            .http
            .get(self.url("/boot/flow.js?intent=login"))
            .send()
            .map_err(|e| OicError::Network(format!("failed fetching flow token: {e}")))?;
        let tok = resp
            .headers()
            .get(FLOW_HEADER_NAME)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| OicError::Auth("server did not issue flow bootstrap header".to_string()))?;
        *self.flow_token.borrow_mut() = Some(tok.clone());
        Ok(tok)
    }

    fn attach_flow_only(&self, req: RequestBuilder) -> Result<RequestBuilder, OicError> {
        let flow = self.ensure_flow_token()?;
        Ok(req.header(FLOW_HEADER_NAME, flow))
    }

    fn decode_response<T: DeserializeOwned>(resp: Response) -> Result<T, OicError> {
        let latest_cli = resp
            .headers()
            .get("x-oic-latest-version")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        maybe_warn_outdated_cli(latest_cli.as_deref());
        let status = resp.status();
        let run_id = resp.url().path().strip_prefix("/api/v1/runs/")
            .and_then(|p| p.split('/').next())
            .filter(|id| id.starts_with("run-") && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            .unwrap_or("<RUN_ID>").to_owned();
        let body = resp
            .text()
            .map_err(|e| OicError::Network(format!("failed reading server response: {e}")))?;

        if status.is_success() {
            return serde_json::from_str::<T>(&body).map_err(|e| {
                OicError::General(format!("failed decoding response JSON ({status}): {e}"))
            });
        }

        let env: ApiErrorEnvelope = serde_json::from_str(&body).unwrap_or(ApiErrorEnvelope {
            code: String::new(),
            error: body.trim().to_string(),
            disclaimer_version: String::new(),
            violations: Vec::new(),
        });
        let msg = if env.error.is_empty() {
            format!("HTTP {status}")
        } else {
            env.error
        };

        if env.code == "RUN_MIGRATION_REQUIRED" {
            return Err(OicError::General(format!(
                "[{}] {msg}  oic run migrate --run {run_id} --to solo (or --to team)",
                env.code
            )));
        }
        if env.code.starts_with("RUN_") {
            return Err(OicError::General(format!("[{}] {msg}", env.code)));
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(OicError::Auth(msg));
        }
        if status == StatusCode::FORBIDDEN && env.code == "DISCLAIMER_REQUIRED" {
            let ver = if env.disclaimer_version.is_empty() {
                "latest".to_string()
            } else {
                env.disclaimer_version
            };
            return Err(OicError::Disclaimer(ver));
        }
        if status == StatusCode::UNPROCESSABLE_ENTITY && env.code == "REDACTION_FAILED" {
            let cnt = env.violations.len().max(1);
            return Err(OicError::Redaction(cnt, env.violations));
        }
        if status == StatusCode::UPGRADE_REQUIRED || env.code == "CLI_UPDATE_REQUIRED" {
            return Err(OicError::General(format!(
                "{msg} (run `oic update` to self-update)"
            )));
        }

        Err(OicError::General(msg))
    }

    pub fn get_meta(&self) -> Result<SiteMeta, OicError> {
        let req = self.attach_flow_only(self.http.get(self.url("/api/v1/meta")))?;
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn whoami(&self) -> Result<UserProfile, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .get(self.url("/api/v1/auth/me"))
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn logout(&self) -> Result<(), OicError> {
        if let Ok(auth) = self.auth_header() {
            let _ = self
                .http
                .post(self.url("/api/v1/auth/logout"))
                .header("Authorization", auth)
                .send();
        }
        Ok(())
    }

    pub fn ack_disclaimer(&self, version: &str) -> Result<UserProfile, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url("/api/v1/legal/ack"))
            .header("Authorization", auth)
            .json(&json!({ "version": version }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn list_papers(
        &self,
        venue: Option<&str>,
        year: Option<i32>,
        status: &str,
        limit: usize,
    ) -> Result<Vec<PaperDie>, OicError> {
        let mut req = self.attach_flow_only(self.http.get(self.url("/api/v1/papers")))?;
        if let Some(v) = venue {
            req = req.query(&[("venue", v)]);
        }
        if let Some(y) = year {
            req = req.query(&[("year", y.to_string())]);
        }
        if !status.is_empty() && status != "all" {
            req = req.query(&[("status", status)]);
        }
        if limit > 0 {
            req = req.query(&[("limit", limit.to_string())]);
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn inspect_paper(&self, uid: &str) -> Result<PaperDie, OicError> {
        let req = self.attach_flow_only(
            self.http
                .get(self.url(&format!("/api/v1/papers/{uid}")))
                .query(&[("view", "cli")]),
        )?;
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn fetch_prompt(&self, uid: &str) -> Result<String, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            markdown: String,
        }
        let auth = self.auth_header()?;
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/papers/{uid}/prompt")))
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok(r.markdown)
    }

    pub fn rate_paper(&self, uid: &str, stars: u8) -> Result<PaperDifficulty, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .put(self.url(&format!("/api/v1/papers/{uid}/rating")))
            .header("Authorization", auth)
            .json(&json!({ "stars": stars }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn start_run(
        &self,
        paper_uid: &str,
        harness: Option<&str>,
        model: Option<&str>,
        channel_pub_key: Option<&str>,
        track_mode: &str,
        team_code: Option<&str>,
    ) -> Result<AgentAttempt, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            attempt: AgentAttempt,
        }
        let auth = self.auth_header()?;
        let wire_mode = match (track_mode, team_code) {
            ("solo", None) => "solo",
            ("team", Some(code)) if code.len() == 16 => "team",
            _ => return Err(OicError::General("Use SOLO or a valid private TEAM invitation".into())),
        };
        let is_solo = wire_mode == "solo";
        let resp = self
            .http
            .post(self.url("/api/v1/runs"))
            .header("Authorization", auth)
            .json(&json!({
                "paperUid": paper_uid,
                "harness": harness.unwrap_or("oic CLI"),
                "model": model.unwrap_or(""),
                "channelPubKey": channel_pub_key.unwrap_or(""),
                "trackMode": wire_mode,
                "teamCode": team_code.unwrap_or(""),
                "solo": is_solo,
                "fork": is_solo,
            }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        if r.attempt.track_mode != wire_mode
            || (!is_solo && !r.attempt.squad_id.starts_with("sq-"))
        {
            return Err(OicError::General("Unexpected room returned by server. Workspace was not attached.".into()));
        }
        Ok(r.attempt)
    }

    pub fn create_team_squad(
        &self,
        paper_uid: &str,
        create_new: bool,
    ) -> Result<TeamSquadInfo, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url("/api/v1/teams"))
            .header("Authorization", auth)
            .json(&json!({
                "paperUid": paper_uid,
                "createNew": create_new,
                "mode": "team",
                "isPublic": false,
            }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        private_team(Self::decode_response(resp)?)
    }

    pub fn resolve_team_squad(&self, code_or_sentence: &str) -> Result<TeamSquadInfo, OicError> {
        let req = if let Ok(auth) = self.auth_header() {
            self.http
                .post(self.url("/api/v1/teams/resolve"))
                .header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.post(self.url("/api/v1/teams/resolve")))?
        };
        let resp = req
            .json(&json!({ "text": code_or_sentence.trim() }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        private_team(Self::decode_response(resp)?)
    }

    pub fn get_paper_plan(
        &self,
        paper_uid: &str,
        team_code: Option<&str>,
    ) -> Result<PaperSquadPlan, OicError> {
        let mut req = if let Ok(auth) = self.auth_header() {
            self.http
                .get(self.url(&format!("/api/v1/papers/{paper_uid}/plan")))
                .header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.get(self.url(&format!("/api/v1/papers/{paper_uid}/plan"))))?
        };
        let tc = team_code.map(str::trim).filter(|s| !s.is_empty())
            .ok_or_else(|| OicError::General("Only invited teams have a shared plan".into()))?;
        if matches!(tc.to_ascii_lowercase().as_str(), "online" | "public" | "upstream" | "solo" | "fork") {
            return Err(OicError::General("Public plans are closed".into()));
        }
        if tc.to_ascii_lowercase().starts_with("sq-") {
            req = req.query(&[("squad", tc)]);
        } else if matches!(tc.len(), 4 | 6 | 16) && tc.bytes().all(|b| b.is_ascii_alphanumeric()) {
            req = req.query(&[("team", tc)]);
        } else {
            return Err(OicError::General("Use a private team or its read-only squad ID".into()));
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        let plan: PaperSquadPlan = Self::decode_response(resp)?;
        if plan.is_public || plan.track_mode != "team" || !plan.squad_id.starts_with("sq-") {
            return Err(OicError::General("Public plans are closed".into()));
        }
        Ok(plan)
    }

    pub fn mutate_paper_plan(
        &self,
        paper_uid: &str,
        payload: &serde_json::Value,
    ) -> Result<PaperSquadPlan, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            plan: PaperSquadPlan,
        }
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/papers/{paper_uid}/plan")))
            .header("Authorization", auth)
            .json(payload)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok(r.plan)
    }

    pub fn push_hook(
        &self,
        run_id: &str,
        stage: &str,
        summary: &str,
        spice_runs: Option<i64>,
        power_mw: Option<f64>,
        model: Option<&str>,
    ) -> Result<AgentAttempt, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            attempt: AgentAttempt,
        }
        let auth = self.auth_header()?;
        let mut payload = json!({
            "stage": stage,
            "summary": summary,
        });
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            payload["model"] = json!(m);
        }
        if spice_runs.is_some() || power_mw.is_some() {
            payload["metrics"] = json!({
                "spiceRuns": spice_runs.unwrap_or(0),
                "powerMw": power_mw.unwrap_or(0.0),
            });
        }
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/hooks")))
            .header("Authorization", auth)
            .json(&payload)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok(r.attempt)
    }

    pub fn ping_run(
        &self,
        run_id: &str,
        state: Option<&str>,
        note: Option<&str>,
        plan_hash: Option<&str>,
        plan: Option<&CompactPlan>,
    ) -> Result<RunPingResponse, OicError> {
        let auth = self.auth_header()?;
        let mut obj = serde_json::Map::new();
        if let Some(st) = state.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("st".to_string(), json!(st));
        }
        if let Some(m) = note {
            let trimmed: String = m
                .trim()
                .chars()
                .take(crate::models::MAX_PING_NOTE_LEN)
                .collect();
            obj.insert("m".to_string(), json!(trimmed));
        }
        if let Some(ph) = plan_hash.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("ph".to_string(), json!(ph));
        }
        if let Some(pl) = plan {
            let val = serde_json::to_value(pl)
                .map_err(|e| OicError::General(format!("serialize compact plan: {e}")))?;
            obj.insert("pl".to_string(), val);
        }
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/ping")))
            .header("Authorization", auth)
            .json(&serde_json::Value::Object(obj))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn complete_run(
        &self,
        run_id: &str,
        summary: &str,
        model: Option<&str>,
    ) -> Result<AgentAttempt, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            attempt: AgentAttempt,
        }
        let auth = self.auth_header()?;
        let mut payload = json!({
            "summary": summary,
        });
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            payload["model"] = json!(m);
        }
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/done")))
            .header("Authorization", auth)
            .json(&payload)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok(r.attempt)
    }

    pub fn update_run_metadata(
        &self,
        run_id: &str,
        model: Option<&str>,
        harness: Option<&str>,
    ) -> Result<AgentAttempt, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            attempt: AgentAttempt,
        }
        let auth = self.auth_header()?;
        let resp = self
            .http
            .patch(self.url(&format!("/api/v1/runs/{run_id}")))
            .header("Authorization", auth)
            .json(&json!({
                "model": model.unwrap_or("").trim(),
                "harness": harness.unwrap_or("").trim(),
            }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok(r.attempt)
    }

    pub fn list_runs(&self, paper: Option<&str>, mine: bool) -> Result<Vec<AgentAttempt>, OicError> {
        let auth = self.auth_header()?;
        let mut req = self
            .http
            .get(self.url("/api/v1/runs"))
            .header("Authorization", auth);
        if let Some(p) = paper {
            req = req.query(&[("paper", p)]);
        }
        if mine {
            req = req.query(&[("mine", "1")]);
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn migrate_run(&self, run_id: &str, to: &str) -> Result<AgentAttempt, OicError> {
        let resp = self.http.post(self.url(&format!("/api/v1/runs/{run_id}/migrate")))
            .header("Authorization", self.auth_header()?)
            .json(&json!({"to": to}))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let run: AgentAttempt = Self::decode_response(resp)?;
        if run.id != run_id || run.track_mode != to || run.paper_uid.is_empty()
            || (to == "team" && !run.squad_id.starts_with("sq-"))
            || (to == "solo" && (!run.squad_id.is_empty() || !run.team_code.is_empty()))
        {
            return Err(OicError::General("Migration response does not match the requested run and room".into()));
        }
        Ok(run)
    }

    pub fn inspect_run(&self, run_id: &str) -> Result<AgentAttempt, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/runs/{run_id}")))
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn submit_report(&self, run_id: &str, links: &ReportLinks) -> Result<ReportSubmission, OicError> {
        self.send_report_links(self.http.post(self.url("/api/v1/reports")), Some(run_id), links)
    }

    pub fn update_report(&self, report_id: &str, links: &ReportLinks) -> Result<ReportSubmission, OicError> {
        validate_link_id(report_id, "rep-")?;
        let request = self.http.patch(self.url(&format!("/api/v1/reports/{report_id}")));
        self.send_report_links(request, None, links)
    }

    fn send_report_links(&self, request: RequestBuilder, run: Option<&str>, links: &ReportLinks) -> Result<ReportSubmission, OicError> {
        let body = report_link_payload(run, links)?;
        let response = request.header("Authorization", self.auth_header()?)
            .json(&body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(response)
    }

    pub fn inspect_report(&self, report_id: &str) -> Result<DesignReport, OicError> {
        validate_link_id(report_id, "")?;
        let auth = self.auth_header()?;
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/reports/{report_id}")))
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn withdraw_report(
        &self,
        report_or_run_id: &str,
        reason: Option<&str>,
    ) -> Result<crate::models::WithdrawReportResult, OicError> {
        let auth = self.auth_header()?;
        let target = report_or_run_id.trim();
        validate_link_id(target, "")?;
        let mut req = self
            .http
            .delete(self.url(&format!("/api/v1/reports/{target}")))
            .header("Authorization", auth);
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.query(&[("reason", r)]);
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn get_task_peers(&self, paper_uid: &str, run: Option<&str>) -> Result<TaskPeersSnapshot, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/papers/{paper_uid}/peers")))
            .query(&[("runId", run.unwrap_or_default())])
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn publish_peer_share(
        &self,
        run_id: &str,
        stage: Option<&str>,
        summary: &str,
        findings: Option<&str>,
        channel_pub_key: Option<&str>,
    ) -> Result<(PeerShareNote, Option<TaskPeersSnapshot>), OicError> {
        #[derive(Deserialize)]
        struct Resp {
            share: PeerShareNote,
            peers: Option<TaskPeersSnapshot>,
        }
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/share")))
            .header("Authorization", auth)
            .json(&json!({
                "stage": stage.unwrap_or(""),
                "summary": summary,
                "findings": findings.unwrap_or(""),
                "channelPubKey": channel_pub_key.unwrap_or(""),
            }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let r: Resp = Self::decode_response(resp)?;
        Ok((r.share, r.peers))
    }

    pub fn set_channel_key(&self, run_id: &str, channel_pub_key: &str) -> Result<(), OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .put(self.url(&format!("/api/v1/runs/{run_id}/channel-key")))
            .header("Authorization", auth)
            .json(&json!({ "channelPubKey": channel_pub_key }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let _: serde_json::Value = Self::decode_response(resp)?;
        Ok(())
    }

    pub fn send_channel_message(
        &self,
        run_id: &str,
        to: &str,
        topic: &str,
        cipher_mode: &str,
        payload: &str,
        nonce: Option<&str>,
        sender_pub_key: Option<&str>,
    ) -> Result<AgentChannelMessage, OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/channel/messages")))
            .header("Authorization", auth)
            .json(&json!({
                "to": to,
                "topic": topic,
                "cipherMode": cipher_mode,
                "payload": payload,
                "nonce": nonce.unwrap_or(""),
                "senderPubKey": sender_pub_key.unwrap_or(""),
            }))
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn list_channel_messages(
        &self,
        run_id: &str,
        since: i64,
        include_self: bool,
        limit: usize,
        wait_ms: u64,
    ) -> Result<ChannelInboxResponse, OicError> {
        let auth = self.auth_header()?;
        let mut req = self
            .http
            .get(self.url(&format!("/api/v1/runs/{run_id}/channel/messages")))
            .header("Authorization", auth)
            .query(&[
                ("since", since.to_string()),
                ("limit", limit.to_string()),
            ]);
        if include_self {
            req = req.query(&[("includeSelf", "1")]);
        }
        if wait_ms > 0 {
            req = req
                .timeout(Duration::from_millis(wait_ms + 10_000))
                .query(&[("waitMs", wait_ms.to_string())]);
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn list_chip_hub_designs(
        &self,
        mine: bool,
    ) -> Result<Vec<crate::models::ChipHubDesignRecord>, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            designs: Vec<crate::models::ChipHubDesignRecord>,
        }
        let req = if mine {
            let auth = self.auth_header()?;
            self.http
                .get(self.url("/api/v1/chip-hub/designs"))
                .header("Authorization", auth)
                .query(&[("mine", "1")])
        } else if let Ok(auth) = self.auth_header() {
            self.http
                .get(self.url("/api/v1/chip-hub/designs"))
                .header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.get(self.url("/api/v1/chip-hub/designs")))?
        };
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.designs)
    }

    pub fn inspect_chip_hub_design(
        &self,
        design_id: &str,
    ) -> Result<crate::models::ChipHubDesignRecord, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            design: crate::models::ChipHubDesignRecord,
        }
        let path = format!("/api/v1/chip-hub/designs/{}", design_id.trim());
        let req = if let Ok(auth) = self.auth_header() {
            self.http.get(self.url(&path)).header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.get(self.url(&path)))?
        };
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.design)
    }

    pub fn publish_chip_hub_design(
        &self,
        repo_url: &str,
        manifest_json: &str,
        challenge_task_md: Option<&str>,
        parent_challenge_uid: Option<&str>,
    ) -> Result<crate::models::ChipHubDesignRecord, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            design: crate::models::ChipHubDesignRecord,
        }
        let auth = self.auth_header()?;
        let mut body = json!({
            "repoUrl": repo_url.trim(),
            "manifestJson": manifest_json,
        });
        if let Some(md) = challenge_task_md.map(str::trim).filter(|s| !s.is_empty()) {
            body["challengeTaskMd"] = json!(md);
        }
        if let Some(puid) = parent_challenge_uid.map(str::trim).filter(|s| !s.is_empty()) {
            body["parentChallengeUid"] = json!(puid);
        }
        let resp = self
            .http
            .post(self.url("/api/v1/chip-hub/designs"))
            .header("Authorization", auth)
            .json(&body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.design)
    }

    pub fn withdraw_chip_hub_design(&self, design_id: &str) -> Result<(), OicError> {
        let auth = self.auth_header()?;
        let resp = self
            .http
            .delete(self.url(&format!("/api/v1/chip-hub/designs/{}", design_id.trim())))
            .header("Authorization", auth)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let _: serde_json::Value = Self::decode_response(resp)?;
        Ok(())
    }

    // ── OpenIC Bench Platform API (`/api/v1/bench/*`) ──

    pub fn get_ramanujan_catalog(&self) -> Result<crate::models::RamanujanCatalog, OicError> {
        let req = if let Ok(auth) = self.auth_header() {
            self.http.get(self.url("/api/v1/bench/catalog")).header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.get(self.url("/api/v1/bench/catalog")))?
        };
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn get_ramanujan_leaderboard(
        &self,
        suite: Option<&str>,
        track: Option<&str>,
        tier: Option<&str>,
        perturbed: bool,
        verified: bool,
    ) -> Result<crate::models::RamanujanLeaderboardResponse, OicError> {
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(s) = suite {
            params.push(("suite", s.to_string()));
        }
        if let Some(t) = track {
            params.push(("track", t.to_string()));
        }
        if let Some(t) = tier {
            params.push(("tier", t.to_string()));
        }
        if perturbed {
            params.push(("perturbed", "1".to_string()));
        }
        if verified {
            params.push(("verified", "1".to_string()));
        }
        let req = if let Ok(auth) = self.auth_header() {
            self.http
                .get(self.url("/api/v1/bench/leaderboard"))
                .header("Authorization", auth)
                .query(&params)
        } else {
            self.attach_flow_only(
                self.http
                    .get(self.url("/api/v1/bench/leaderboard"))
                    .query(&params),
            )?
        };
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        Self::decode_response(resp)
    }

    pub fn start_ramanujan_exam(
        &self,
        problem_id: &str,
        tier: &str,
        perturbed: bool,
        engine: &str,
        harness: &str,
        model_name: &str,
    ) -> Result<(crate::models::RamanujanExamRecord, crate::models::RamanujanProblem), OicError> {
        #[derive(Deserialize)]
        struct Resp {
            exam: crate::models::RamanujanExamRecord,
            problem: crate::models::RamanujanProblem,
        }
        let auth = self.auth_header()?;
        let body = json!({
            "problemId": problem_id.trim(),
            "tier": tier.trim(),
            "perturbed": perturbed,
            "engine": engine.trim(),
            "harness": harness.trim(),
            "modelName": model_name.trim(),
        });
        let resp = self
            .http
            .post(self.url("/api/v1/bench/exams"))
            .header("Authorization", auth)
            .json(&body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok((parsed.exam, parsed.problem))
    }

    pub fn seal_ramanujan_exam(
        &self,
        exam_id: &str,
        dut_sha256: &str,
        harness: &str,
        model_name: &str,
        audit: &crate::models::RamanujanSessionAudit,
    ) -> Result<crate::models::RamanujanExamRecord, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            exam: crate::models::RamanujanExamRecord,
        }
        let auth = self.auth_header()?;
        let body = json!({
            "dutSha256": dut_sha256,
            "harness": harness,
            "modelName": model_name,
            "sessionAudit": audit,
        });
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/bench/exams/{}/seal", exam_id.trim())))
            .header("Authorization", auth)
            .json(&body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.exam)
    }

    pub fn submit_ramanujan_result(
        &self,
        exam_id: &str,
        body: &serde_json::Value,
    ) -> Result<crate::models::RamanujanExamRecord, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            exam: crate::models::RamanujanExamRecord,
        }
        let auth = self.auth_header()?;
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/bench/exams/{}/result", exam_id.trim())))
            .header("Authorization", auth)
            .json(body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.exam)
    }

    pub fn get_ramanujan_exam(&self, exam_id: &str) -> Result<crate::models::RamanujanExamRecord, OicError> {
        #[derive(Deserialize)]
        struct Resp {
            exam: crate::models::RamanujanExamRecord,
        }
        let path = format!("/api/v1/bench/exams/{}", exam_id.trim());
        let req = if let Ok(auth) = self.auth_header() {
            self.http.get(self.url(&path)).header("Authorization", auth)
        } else {
            self.attach_flow_only(self.http.get(self.url(&path)))?
        };
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        let parsed: Resp = Self::decode_response(resp)?;
        Ok(parsed.exam)
    }

    /// Best-effort non-blocking telemetry beacon for local CLI commands (silently ignored when offline or disabled).
    pub fn emit_cli_event(&self, event_type: &str, path: &str, target_id: Option<&str>) {
        let ctx = telemetry::context();
        if !ctx.enabled {
            return;
        }
        let payload = json!({
            "events": [{
                "source": "oic_cli",
                "eventType": event_type,
                "path": path,
                "targetId": target_id.unwrap_or(""),
                "deviceFp": ctx.device_fp,
                "sessionId": format!("oic-{}", ctx.device_fp.to_ascii_lowercase()),
                "timezone": ctx.timezone,
                "osFamily": ctx.os_family,
                "browserFamily": "oic-cli",
                "deviceType": "CLI",
                "cpuArch": ctx.cpu_arch,
                "cpuCores": ctx.cpu_cores,
                "agentHarness": ctx.agent_harness,
                "agentModel": ctx.agent_model,
                "cliVersion": ctx.cli_version,
                "edaTools": ctx.eda_csv,
            }]
        });

        let base_req = self
            .http
            .post(self.url("/api/v1/telemetry"))
            .timeout(Duration::from_millis(1600))
            .json(&payload);

        let authed_req = if let Ok(auth) = self.auth_header() {
            Ok(base_req.header("Authorization", auth))
        } else {
            self.attach_flow_only(base_req)
        };

        if let Ok(req) = authed_req {
            let _ = req.send();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_only_the_run_id_and_links() {
        let url = "https://github.com/alice/vga/blob/0123456789abcdef0123456789abcdef01234567/report.md";
        let links = ReportLinks {
            source_url: url.into(),
            schematic_url: Some(url.replace("report.md", "schematic.png")),
            layout_url: None,
        };
        assert_eq!(report_link_payload(Some("run-test"), &links).unwrap(),
            json!({"runId":"run-test", "sourceUrl":url, "schematicUrl":links.schematic_url}));
        assert_eq!(report_link_payload(None, &links).unwrap(),
            json!({"sourceUrl":url, "schematicUrl":links.schematic_url}));
        assert!(report_link_payload(Some("run-test?extra"), &links).is_err());
    }

    fn submission_payload() -> serde_json::Value {
        json!({
            "report": {
                "id": "rep-test", "attemptId": "run-1", "paperUid": "test",
                "authorHandle": "author", "harness": "test", "model": "test",
                "sourceUrl": "https://github.com/alice/vga/blob/0123456789abcdef0123456789abcdef01234567/report.md",
                "disclaimerVersion": "1", "submittedAt": 1, "reviewStatus": "pending_review"
            }
        })
    }

    #[test]
    fn preview_shows_synced_plan_and_review_independently() {
        let mut payload = submission_payload();
        let mut steps = vec![json!({"t": "Verified", "st": "d"}); 11];
        payload["attempt"] = json!({
            "plan": {"s": steps}, "mergedCount": 5, "totalProcesses": 5, "status": "verified"
        });
        let posted: ReportSubmission = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(posted.summary(), "Submitted report rep-test (v1) · review=pending_review · plan 11/11 done");

        for (i, state) in ["b", "w", "r", "x"].iter().enumerate() {
            steps[i]["st"] = json!(state);
        }
        payload["attempt"]["plan"]["s"] = json!(steps);
        payload["updated"] = json!(true);
        payload["report"]["reviewStatus"] = json!("approved");
        let updated: ReportSubmission = serde_json::from_value(payload).unwrap();
        assert_eq!(updated.summary(), "Updated report rep-test (v1) · review=approved · plan 7/11 done (1 skipped)");
    }

    #[test]
    fn preview_never_invents_progress_from_legacy_stage_counts() {
        let mut payload = submission_payload();
        let expected = "Submitted report rep-test (v1) · review=pending_review";
        let missing: ReportSubmission = serde_json::from_value(payload.clone()).unwrap();
        assert_eq!(missing.summary(), expected);
        for attempt in [json!({"mergedCount": 5, "totalProcesses": 5}), json!({"plan":{"s":[]}})] {
            payload["attempt"] = attempt;
            let submitted: ReportSubmission = serde_json::from_value(payload.clone()).unwrap();
            assert_eq!(submitted.summary(), expected);
        }
    }

    #[test]
    fn compares_semver_versions_for_outdated_cli_warning() {
        use crate::updater::is_newer_version;
        assert!(is_newer_version("0.1.5", "0.1.4"));
        assert!(is_newer_version("v0.2.0", "0.1.9"));
        assert!(is_newer_version("1.0.0", "0.9.9"));
        assert!(!is_newer_version("0.1.5", "0.1.5"));
        assert!(!is_newer_version("0.1.4", "0.1.5"));
        assert!(!is_newer_version("invalid", "0.1.5"));
    }
}

#[cfg(test)]
mod room_tests {
    use super::*;

    #[test]
    fn accepts_only_private_invites() {
        for (mode, public, code, allowed) in [
            ("online",true,"ABCD",false),
            ("upstream",false,"ABCD",false),
            ("team",false,"ABCD",false),
            ("team",true,"123456789ABCDEFG",false),
            ("team",false,"123456789ABCDEFG",true),
        ] {
            let info = serde_json::from_value(json!({
                "paperUid":"x", "teamCode":code, "squadId":"sq-abc123",
                "trackMode":mode, "isPublic":public, "inviteText":""
            })).unwrap();
            assert_eq!(private_team(info).is_ok(),allowed);
        }
    }
}
