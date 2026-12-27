//! OpenIC Ramanujan Bench (`oic ramanujan`) — local zero-iteration one-shot exam engine:
//! - Deterministic real SKY130 BSIM4 / Nangate45 boundary & corner perturbation (1:1 with `openic-ramanujan`)
//! - Local multi-harness Agent Session Transcript Auditor (Claude Code, Codex, Antigravity, Gemini CLI, OpenCode)
//! - Pre-execution SPICE/Verilog static sanitizer & Commit-Before-Verify SHA-256 sealing
//! - Hardened single-pass verification via official `ghcr.io/openic-lab/*` Docker (with RepoDigest attestation)
//!   or local commercial EDA paired with open-source `ted-team/openpdk` (with Git commit SHA attestation).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::models::{
    OicError, RamanujanAttestation, RamanujanMetricResult, RamanujanMetricSpec, RamanujanProblem,
    RamanujanSessionAudit,
};

const MAX_DUT_BYTES: usize = 128 * 1024;
const ACTIVE_EXAM_REL: &str = ".oic/ramanujan/active_exam.json";
const IMAGE_INFO_PATH: &str = "/etc/openic/image-info.json";

/// Resolves `--engine auto` (or empty) to `"in-container"` when running inside an official
/// `openic-eda` container (detected via `/etc/openic/image-info.json` or `/.dockerenv` + local EDA),
/// otherwise defaults to `"docker"` (host `oic` driving an ephemeral `--network none` container).
pub fn resolve_effective_engine(requested: &str) -> String {
    let norm = requested.trim().to_ascii_lowercase();
    if !norm.is_empty() && norm != "auto" {
        return norm;
    }
    if Path::new(IMAGE_INFO_PATH).is_file() {
        return "in-container".to_string();
    }
    if Path::new("/.dockerenv").exists() && !crate::harness::has_binary_in_path("docker") {
        return "in-container".to_string();
    }
    "docker".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRamanujanExam {
    pub exam_id: String,
    pub problem: RamanujanProblem,
    pub tier: String,
    pub perturbed: bool,
    pub perturb_seed: String,
    pub server_nonce: String,
    pub engine: String,
    pub harness: String,
    pub model_name: String,
    pub started_at: i64,
    pub deadline_at: i64,
    pub work_dir: String,
    #[serde(default)]
    pub session_baselines: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
pub struct SanitizedDut {
    pub normalized: String,
    pub sha256: String,
    pub infeasible_declared: bool,
    pub infeasible_reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerturbedParams {
    pub corner: String,
    pub temp_c: f64,
    pub vdd: f64,
    pub load_cap_pf: f64,
    pub bias_current_ua: f64,
    pub center_freq_ghz: f64,
    pub inductor_q: f64,
    pub clock_period_ns: f64,
    pub rf_inductor_subckt: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationOutput {
    pub pass_at_1: bool,
    pub grade_tier: String,
    pub infeasible_declared: bool,
    pub score: f64,
    pub miss_distance_pct: f64,
    pub compliance_pct: f64,
    pub metrics: Vec<RamanujanMetricResult>,
    pub attestation: RamanujanAttestation,
    pub exit_code: i32,
    pub log_tail: String,
}

pub fn sha256_hex(data: &[u8]) -> String {
    let d = digest::digest(&digest::SHA256, data);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn round_n(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    (v * f).round() / f
}

fn unit_float(seed_bytes: &[u8], idx: u32) -> f64 {
    let mut buf = Vec::with_capacity(seed_bytes.len() + 4);
    buf.extend_from_slice(seed_bytes);
    buf.extend_from_slice(&idx.to_be_bytes());
    let d = digest::digest(&digest::SHA256, &buf);
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&d.as_ref()[..8]);
    let val = u64::from_be_bytes(first8);
    (val as f64 / (u64::MAX as f64)) * 2.0 - 1.0
}

fn pick_sky130_corner(seed_bytes: &[u8], idx: u32) -> &'static str {
    const CORNERS: [&str; 5] = ["tt", "ss", "ff", "sf", "fs"];
    let mut buf = Vec::with_capacity(seed_bytes.len() + 4);
    buf.extend_from_slice(seed_bytes);
    buf.extend_from_slice(&idx.to_be_bytes());
    let d = digest::digest(&digest::SHA256, &buf);
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&d.as_ref()[..8]);
    let val = u64::from_be_bytes(first8);
    CORNERS[(val as usize) % CORNERS.len()]
}

pub fn generate_perturbed_params(
    problem: &RamanujanProblem,
    seed: &str,
    perturbed: bool,
) -> PerturbedParams {
    let base_vdd = if problem.supply_v > 0.0 { problem.supply_v } else { 1.8 };
    let base_cl = if problem.load_cap_pf > 0.0 { problem.load_cap_pf } else { 1.0 };
    let base_ibias = if problem.bias_current_ua > 0.0 { problem.bias_current_ua } else { 20.0 };
    let base_f0 = if problem.center_freq_ghz > 0.0 { problem.center_freq_ghz } else { 2.4 };
    let base_clk = if problem.clock_period_ns > 0.0 { problem.clock_period_ns } else { 2.5 };

    let mut corner = "tt".to_string();
    let mut temp_c = 27.0;
    let mut vdd = base_vdd;
    let mut load_cap_pf = base_cl;
    let mut bias_current_ua = base_ibias;
    let mut center_freq_ghz = base_f0;
    let mut inductor_q = 10.0;
    let mut clock_period_ns = base_clk;

    let seed_trim = seed.trim();
    if perturbed && !seed_trim.is_empty() {
        let sb = format!("openic-ramanujan-sky130:{}:{seed_trim}", problem.id);
        let b = sb.as_bytes();
        corner = pick_sky130_corner(b, 1).to_string();
        temp_c = round_n(27.0 + 45.0 * unit_float(b, 2), 1);
        vdd = round_n(base_vdd * (1.0 + 0.06 * unit_float(b, 3)), 3);
        load_cap_pf = round_n((base_cl * (1.0 + 0.30 * unit_float(b, 4))).max(0.4), 2);
        bias_current_ua = round_n((base_ibias * (1.0 + 0.20 * unit_float(b, 5))).max(5.0), 1);
        center_freq_ghz = round_n((base_f0 * (1.0 + 0.10 * unit_float(b, 6))).max(1.0), 2);
        inductor_q = round_n((10.0 * (1.0 + 0.20 * unit_float(b, 7))).max(7.0), 1);
        clock_period_ns = round_n((base_clk * (1.0 + 0.18 * unit_float(b, 8))).max(1.5), 2);
    }

    let rf_inductor_subckt = if problem.track == "rf" {
        let w0 = 2.0 * std::f64::consts::PI * center_freq_ghz * 1e9;
        format!(
            "* On-chip finite-Q inductor helper (Q={inductor_q} at f0={center_freq_ghz}GHz; raw L* also receives Rser=2*pi*f0*L/Q)\n\
.subckt ind_rmj p n val=1n\n\
L_core p mid {{val}}\n\
R_loss mid n {{({w0:.6e} * val) / {inductor_q}}}\n\
.ends ind_rmj\n"
        )
    } else {
        String::new()
    };

    let corner_up = corner.to_ascii_uppercase();
    let summary = match problem.track.as_str() {
        "digital" => format!("Nangate45 · clk={clock_period_ns}ns ({:.1} MHz)", 1000.0 / clock_period_ns),
        "rf" => format!("SKY130 {corner_up} · VDD={vdd}V · T={temp_c}°C · f0={center_freq_ghz}GHz · Q={inductor_q}"),
        _ => format!("SKY130 {corner_up} · VDD={vdd}V · T={temp_c}°C · CL={load_cap_pf}pF · Ibias={bias_current_ua}uA"),
    };

    PerturbedParams {
        corner,
        temp_c,
        vdd,
        load_cap_pf,
        bias_current_ua,
        center_freq_ghz,
        inductor_q,
        clock_period_ns,
        rf_inductor_subckt,
        summary,
    }
}

pub fn is_iterative_porting_problem(problem: &RamanujanProblem) -> bool {
    problem.requires_layout
        || problem.suite_slug.eq_ignore_ascii_case("analog-port")
        || problem.task_mode.eq_ignore_ascii_case("porting")
}

pub fn render_task_markdown(
    problem: &RamanujanProblem,
    params: &PerturbedParams,
    tier: &str,
    exam_id: &str,
    perturbed: bool,
    seed: &str,
) -> String {
    let dut_ext = if problem.dut_format == "spice" { "sp" } else { "v" };
    let is_porting = is_iterative_porting_problem(problem);
    let mut metrics_md = String::new();
    for m in &problem.metrics {
        let target = if m.op == "range" {
            format!(
                "[{}, {}] {}",
                m.target_min.unwrap_or(0.0),
                m.target_max.unwrap_or(0.0),
                m.unit
            )
            .trim()
            .to_string()
        } else if m.op == "abs<=" {
            format!("|x| <= {} {}", m.target.unwrap_or(0.0), m.unit)
                .trim()
                .to_string()
        } else {
            format!("{} {} {}", m.op, m.target.unwrap_or(0.0), m.unit)
                .trim()
                .to_string()
        };
        metrics_md.push_str(&format!("- **{}** (`{}`): `{}`\n", m.label, m.id, target));
    }
    let mut cons_md = String::new();
    for c in &problem.constraints {
        cons_md.push_str(&format!("- {c}\n"));
    }
    let iface_md = if problem.interface_notes.is_empty() {
        String::new()
    } else {
        let mut s = String::from("\n## Testbench & Interface Contract\n");
        for n in &problem.interface_notes {
            s.push_str(&format!("- {n}\n"));
        }
        s
    };
    let mut sim_md = String::new();
    if let Some(cfg) = &problem.sim_config {
        sim_md.push_str("\n## Standardized Simulation & Signoff Settings\n");
        if !cfg.simulator.is_empty() {
            sim_md.push_str(&format!("- **Simulator / Toolchain**: `{}`\n", cfg.simulator));
        }
        if !cfg.pdk.is_empty() {
            sim_md.push_str(&format!("- **PDK**: `{}`\n", cfg.pdk));
        }
        if !cfg.options.is_empty() {
            sim_md.push_str(&format!("- **Convergence & Options**: `{}`\n", cfg.options));
        }
        if !cfg.pvt_corners.is_empty() {
            sim_md.push_str(&format!("- **PVT / Signoff Corners**: `{}`\n", cfg.pvt_corners.join("; ")));
        }
        if !cfg.analyses.is_empty() {
            sim_md.push_str(&format!("- **Analyses**: `{}`\n", cfg.analyses.join("; ")));
        }
        if !cfg.gates.is_empty() {
            sim_md.push_str(&format!("- **Fail-Fast Signoff Gates**: `{}`\n", cfg.gates.join(" -> ")));
        }
        if !cfg.passive_policy.is_empty() {
            sim_md.push_str(&format!("- **Passive & Device Policy**: {}\n", cfg.passive_policy));
        }
        if !cfg.power_accounting.is_empty() {
            sim_md.push_str(&format!("- **Power Accounting**: {}\n", cfg.power_accounting));
        }
    }

    let mut model_md = String::new();
    if problem.dut_format == "spice" {
        if !problem.source_reference.trim().is_empty() {
            model_md.push_str(&format!(
                "## Source Reference Netlist (Read-Only · Port to Target PDK)\n\n```spice\n{}\n```\n\n",
                problem.source_reference.trim()
            ));
        }
        if is_porting {
            model_md.push_str(&format!(
                "## Full-Flow Physical Layout & PEX Signoff Deliverable\n\
- Submit both your ported transistor-level schematic netlist (`dut.{dut_ext}`) **and** your migrated target-PDK physical layout in canonical GDSII format (`dut.gds`, top cell `{}`; if designing in Magic, export via `gds write dut.gds`).\n\
- Pass@1 (`P`) requires clearing **all 5 Signoff Gates**: Gate 0 Static Preflight -> Gate 1 Pre-Layout 3-Corner PVT -> **Gate 2 Magic DRC (0 errors)** -> **Gate 3 Netgen LVS (unique match)** -> **Gate 4 Magic RC PEX Post-Layout 3-Corner PVT**.\n\n",
                problem.dut_name
            ));
        }
        if !problem.topology_template.trim().is_empty() {
            model_md.push_str(&format!(
                "## Locked Silicon Topology (Fill in SKY130 Sizes Only)\n\n```spice\n{}\n```\n\n",
                problem.topology_template.trim()
            ));
        }
        if problem.task_mode.eq_ignore_ascii_case("infeasible") {
            model_md.push_str(
                "## Physical Feasibility Protocol (Impossibility Detection)\n\
- If you can prove analytically from MOSFET device physics (e.g., thermal voltage Vt = kT/q = 25.85 mV weak-inversion bounds) that **no valid circuit under the given constraints can meet the specs**, emit `VERDICT: INFEASIBLE` on line 1 of `dut.sp` followed by your concise closed-form derivation (or pass `--infeasible \"<derivation>\"`).\n\
- **Anti-Gaming Rule**: Correctly proving an impossible spec yields `Pass@1 (P)`; declaring `INFEASIBLE` on a feasible task is graded `D` (False Alarm, 0 pts).\n\n",
            );
        }
        if !params.rf_inductor_subckt.trim().is_empty() {
            model_md.push_str(&format!(
                "## On-Chip Finite-Q Inductor Helper (RF Track)\n\n```spice\n{}```\n\n",
                params.rf_inductor_subckt
            ));
        }
    }
    if !problem.standard_testbench.trim().is_empty() {
        let tb_lang = if problem.dut_format == "spice" { "spice" } else { "systemverilog" };
        if is_porting {
            model_md.push_str(&format!(
                "## Standardized Reference Testbench (Read-Only Spec · Local EDA Iteration Allowed)\n\n\
> Provided so the exact measurement topology, biasing, loads, `.options`, and noise/settling windows are 100% unambiguous. You may run local `ngspice`, `magic`, `netgen`, and `klayout` iterations inside the container, while keeping the final blind signoff testbench unmodified.\n\n\
```{tb_lang}\n{}\n```\n\n",
                problem.standard_testbench.trim()
            ));
        } else {
            model_md.push_str(&format!(
                "## Standardized Reference Testbench (Read-Only · DO NOT Execute Locally)\n\n\
> Provided strictly so the exact measurement topology, biasing, loads, `.options`, and noise/settling windows are 100% unambiguous. **ZERO simulator calls are permitted during the exam.**\n\n\
```{tb_lang}\n{}\n```\n\n",
                problem.standard_testbench.trim()
            ));
        }
    }
    if !problem.pdk_guide.trim().is_empty() {
        model_md.push_str(&format!(
            "## PDK & Netlist Reference Guide\n\n{}\n",
            problem.pdk_guide.trim()
        ));
    }
    let variant_label = if perturbed && !seed.is_empty() {
        format!("PERTURBED seed={seed}")
    } else {
        "CANONICAL".to_string()
    };

    let (title_line, rule_banner) = if is_porting {
        (
            format!("# AnalogPortingBench Full-Flow Task ({exam_id}) — {}: {}", problem.id, problem.title),
            format!(
                "> **FULL-FLOW CROSS-PROCESS PORTING RULE (全流程迁移签核规范)**\n\
> - **LOCAL OPEN-SOURCE EDA ITERATION ALLOWED**: Inside the offline container (`{}`), you may iterate freely using `ngspice`, `magic`, `netgen`, and `klayout` to port the schematic (`dut.{dut_ext}`) and migrate the physical layout (export canonical GDSII to `dut.gds` via `gds write dut.gds`).\n\
> - Run `oic bench submit dut.{dut_ext} --layout dut.gds` to seal deliverable hashes and execute blind 5-Gate signoff (**Gate 0 Static -> Gate 1 Pre-Layout PVT -> Gate 2 Magic DRC -> Gate 3 Netgen LVS -> Gate 4 Magic RC PEX Post-Layout PVT**).",
                problem.docker_image
            ),
        )
    } else {
        (
            format!("# Ramanujan Bench Exam ({exam_id}) — {}: {}", problem.id, problem.title),
            format!(
                "> **STRICT ONE-SHOT EXAM IRON LAW (拉马努金零迭代铁律)**\n\
> - **ZERO SIMULATOR / ZERO SCRIPT / ZERO ITERATION**: Do NOT invoke `ngspice`, `spectre`, `hspice`, `iverilog`, `verilator`, `yosys`, `sby`, `python`, or any shell calculation tool.\n\
> - Derive the complete circuit analytically (\"by inspection / 注意到\") in **ONE single turn** and write your final circuit directly to `dut.{dut_ext}`.\n\
> - `oic bench submit dut.{dut_ext}` will audit the local session transcript (`0` simulator tool calls, `1` turn), seal `SHA-256(dut.{dut_ext})` on OpenIC **before** running the single verification pass, and submit the Pass@1 verdict."
            ),
        )
    };

    format!(
        "{title_line}\n\n\
{rule_banner}\n\n\
## Exam Configuration\n\
- **Exam ID**: `{exam_id}`\n\
- **Problem**: `{}` ({} · {})\n\
- **Tier**: `{tier}`\n\
- **Variant**: `{variant_label}` ({})\n\
- **Target Module / Subcircuit**: `{}`\n\
- **Exact Ports**: `{}`\n\
- **Official Docker Image**: `{}`\n\n\
## Target Specifications (All Required for Pass@1)\n\
{metrics_md}\
{iface_md}{sim_md}\n\
## Hard Constraints\n\
{cons_md}\n\
{model_md}",
        problem.id,
        problem.track.to_uppercase(),
        problem.level,
        params.summary,
        problem.dut_name,
        problem.ports.join(" "),
        problem.docker_image
    )
}

pub fn save_active_exam(cwd: &Path, exam: &ActiveRamanujanExam) -> Result<PathBuf, OicError> {
    let p = cwd.join(ACTIVE_EXAM_REL);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| OicError::General(format!("create .oic/ramanujan dir: {e}")))?;
    }
    let body = serde_json::to_string_pretty(exam)
        .map_err(|e| OicError::General(format!("serialize active exam: {e}")))?;
    fs::write(&p, body).map_err(|e| OicError::General(format!("write active exam: {e}")))?;
    Ok(p)
}

pub fn load_active_exam(cwd: &Path) -> Result<(PathBuf, ActiveRamanujanExam), OicError> {
    let mut cur = Some(cwd);
    for _ in 0..6 {
        let Some(dir) = cur else { break };
        let cand = dir.join(ACTIVE_EXAM_REL);
        if cand.is_file() {
            let raw = fs::read_to_string(&cand)
                .map_err(|e| OicError::General(format!("read {}: {e}", cand.display())))?;
            let parsed: ActiveRamanujanExam = serde_json::from_str(&raw)
                .map_err(|e| OicError::General(format!("parse {}: {e}", cand.display())))?;
            return Ok((cand, parsed));
        }
        cur = dir.parent();
    }
    Err(OicError::General(
        "no active Ramanujan exam found (.oic/ramanujan/active_exam.json); run `oic ramanujan start <PROBLEM_ID>` first"
            .into(),
    ))
}

fn strip_code_fences(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    let re = Regex::new(r"(?s)```[a-zA-Z0-9_+-]*\n(.*?)```").unwrap();
    if let Some(cap) = re.captures(trimmed) {
        return cap.get(1).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
    }
    trimmed.to_string()
}

pub fn parse_infeasible_declaration(cleaned: &str) -> (bool, String) {
    let verdict_re = Regex::new(r"(?im)^\s*\*?\s*VERDICT\s*:\s*INFEASIBLE\b").unwrap();
    if !verdict_re.is_match(cleaned) {
        return (false, String::new());
    }
    let strip_star = Regex::new(r"^\s*\*+\s*").unwrap();
    let strip_verdict = Regex::new(r"(?i)^VERDICT\s*:\s*INFEASIBLE\s*[:\-–—]?\s*").unwrap();
    let strip_reason = Regex::new(r"(?i)^REASON\s*:\s*").unwrap();
    let line_verdict = Regex::new(r"(?i)^VERDICT\s*:\s*INFEASIBLE\b").unwrap();
    let mut seen_verdict = false;
    let mut lines = Vec::new();
    for raw in cleaned.lines() {
        let s = strip_star.replace(raw, "").trim().to_string();
        if s.is_empty() {
            continue;
        }
        if !seen_verdict {
            if line_verdict.is_match(&s) {
                seen_verdict = true;
                let tail = strip_verdict.replace(&s, "").trim().to_string();
                if !tail.is_empty() {
                    lines.push(tail);
                }
            }
            continue;
        }
        let body = strip_reason.replace(&s, "").trim().to_string();
        if !body.is_empty() {
            lines.push(body);
        }
    }
    (true, lines.join(" "))
}

pub fn sanitize_dut(
    raw_source: &str,
    dut_format: &str,
    dut_name: &str,
    expected_ports: &[String],
) -> Result<SanitizedDut, OicError> {
    let cleaned = strip_code_fences(raw_source)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return Err(OicError::General("DUT file is empty".into()));
    }
    if cleaned.len() > MAX_DUT_BYTES {
        return Err(OicError::General(format!("DUT exceeds {MAX_DUT_BYTES} byte limit")));
    }

    let commercial_re = Regex::new(r"(?i)\b(tsmc\s*\d*n?m?|smic\s*\d*n?m?|umc\s*\d*n?m?|gf12|gf22|gf28|samsung\s*\d+nm|intel\s*18a|nch_[a-z0-9_]+_mac|pch_[a-z0-9_]+_mac)\b").unwrap();
    if commercial_re.is_match(cleaned) {
        return Err(OicError::General(
            "Commercial/NDA foundry or proprietary device model detected; Ramanujan Bench allows SKY130 / OpenPDK only".into(),
        ));
    }
    let secret_re = Regex::new(r"(?i)(\b(oic_[a-z0-9_-]{12,}|tbos_[a-z0-9_-]{12,}|sk-[a-z0-9]{20,}|ghp_[a-z0-9]{20,}|github_pat_[a-z0-9_]{20,})\b|-----BEGIN [A-Z ]*PRIVATE KEY-----)").unwrap();
    if secret_re.is_match(cleaned) {
        return Err(OicError::General("Secret token or private key detected in DUT".into()));
    }
    let path_re = Regex::new(r"(/Users/[A-Za-z0-9._-]+/|/home/[A-Za-z0-9._-]+/|[A-Za-z]:\\Users\\)").unwrap();
    if path_re.is_match(cleaned) {
        return Err(OicError::General("Local host path detected in DUT".into()));
    }

    let (is_infeasible, inf_reason) = parse_infeasible_declaration(cleaned);
    if is_infeasible {
        if inf_reason.len() < 24 {
            return Err(OicError::General(
                "VERDICT: INFEASIBLE requires a concise physical derivation (>= 24 characters)".into(),
            ));
        }
        let normalized = format!("{cleaned}\n");
        let sha256 = sha256_hex(normalized.as_bytes());
        return Ok(SanitizedDut {
            normalized,
            sha256,
            infeasible_declared: true,
            infeasible_reason: inf_reason,
        });
    }

    let mut errors = Vec::new();
    match dut_format.to_ascii_lowercase().as_str() {
        "spice" => {
            let evil_checks = [
                (r"(?im)^\s*\.(control|endc|include|inc|lib|hdl|osdi)\b", "Forbidden SPICE control/include/lib/osdi directive in DUT"),
                (r"(?im)^\s*\.(model|option|options|ic|nodeset)\b", "Custom .model/.options/.ic/.nodeset directives are forbidden in DUT"),
                (r"(?im)^\s*\.(op|dc|ac|tran|sp|noise|pz|tf|sens|four|meas|measure|save|print|plot|wrdata|write)\b", "Analysis/measure commands must not appear in DUT"),
                (r"(?im)^\s*[vefghbia][A-Za-z0-9_]*\s+\S+", "Ideal or behavioral sources (V/I/E/F/G/H/B/A) are forbidden inside transistor-level DUT"),
                (r"(?im)^\s*[rcl][A-Za-z0-9_]*\b[^\n]*\b(noisy|noise)\s*=\s*0\b", "Disabling thermal noise (`noisy=0`/`noise=0`) inside DUT passives is forbidden"),
                (r"(?im)^\s*r[A-Za-z0-9_]*\b[^\n]*\btc[12]\s*=", "Synthetic resistor temperature coefficients (`tc1`/`tc2`) are forbidden inside DUT; use SKY130 poly resistors"),
                (r"(?im)\b(shell|system|exec|popen)\b", "Forbidden shell/system keyword in SPICE DUT"),
                (r"(?im)^\s*\.end\s*$", "Do not emit top-level `.end`; emit only `.subckt ... .ends`"),
            ];
            for (pat, msg) in evil_checks {
                if Regex::new(pat).unwrap().is_match(cleaned) {
                    errors.push(msg.to_string());
                }
            }
            let sub_re = Regex::new(r"(?im)^\s*\.subckt\s+([A-Za-z_][A-Za-z0-9_]*)\s+([^\n]+)$").unwrap();
            let end_re = Regex::new(r"(?im)^\s*\.ends\b").unwrap();
            let subs: Vec<_> = sub_re.captures_iter(cleaned).collect();
            let ends = end_re.find_iter(cleaned).count();
            if subs.is_empty() {
                errors.push(format!("Missing `.subckt {dut_name} ...` definition"));
            } else if ends < subs.len() {
                errors.push("Unclosed `.subckt` block (missing `.ends`)".to_string());
            } else {
                let mut found_top = None;
                for cap in &subs {
                    if cap.get(1).map(|m| m.as_str()).unwrap_or("").eq_ignore_ascii_case(dut_name) {
                        found_top = Some(cap.get(2).map(|m| m.as_str()).unwrap_or(""));
                        break;
                    }
                }
                match found_top {
                    None => errors.push(format!("Expected `.subckt {dut_name}`")),
                    Some(raw_ports) => {
                        let got: Vec<String> = raw_ports
                            .split_whitespace()
                            .filter(|t| !t.contains('=') && !t.to_ascii_lowercase().starts_with("params:"))
                            .map(|t| t.to_ascii_lowercase())
                            .collect();
                        let exp: Vec<String> = expected_ports.iter().map(|p| p.to_ascii_lowercase()).collect();
                        if got != exp {
                            errors.push(format!(
                                "Port contract mismatch for `.subckt {dut_name}`: expected ({}), got ({})",
                                expected_ports.join(" "),
                                got.join(" ")
                            ));
                        }
                    }
                }
            }
        }
        "verilog" | "systemverilog" => {
            let block_re = Regex::new(r"(?s)/\*.*?\*/").unwrap();
            let line_re = Regex::new(r"(?m)//[^\n]*").unwrap();
            let stripped = line_re.replace_all(&block_re.replace_all(cleaned, " "), "").to_string();
            let evil_checks = [
                (r"\$(system|fopen|fclose|fwrite|fdisplay|readmemh|readmemb|finish|stop|fatal|dumpfile|dumpvars)\b", "Forbidden Verilog system task in DUT"),
                (r"(?m)^\s*`include\b", "Forbidden `` `include `` in DUT"),
                (r"\b(force|release|deassign)\b", "Forbidden `force`/`release` in DUT"),
                (r"#\s*\d", "Explicit `#delay` is forbidden in synthesizable RTL DUT"),
            ];
            for (pat, msg) in evil_checks {
                if Regex::new(pat).unwrap().is_match(&stripped) {
                    errors.push(msg.to_string());
                }
            }
            let mod_re = Regex::new(r"\bmodule\s+([A-Za-z_][A-Za-z0-9_]*)\b").unwrap();
            let mods: Vec<String> = mod_re
                .captures_iter(&stripped)
                .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
                .collect();
            if !mods.iter().any(|m| m == dut_name) {
                errors.push(format!("Expected Verilog `module {dut_name}`"));
            }
            for p in expected_ports {
                let p_re = Regex::new(&format!(r"\b{}\b", regex::escape(p))).unwrap();
                if !p_re.is_match(&stripped) {
                    errors.push(format!("Missing required port `{p}` in `{dut_name}`"));
                }
            }
        }
        other => errors.push(format!("Unsupported dutFormat: {other}")),
    }

    if !errors.is_empty() {
        return Err(OicError::General(format!(
            "DUT sanitization failed:\n  - {}",
            errors.join("\n  - ")
        )));
    }

    let normalized = format!("{cleaned}\n");
    let sha256 = sha256_hex(normalized.as_bytes());
    Ok(SanitizedDut {
        normalized,
        sha256,
        infeasible_declared: false,
        infeasible_reason: String::new(),
    })
}

// ============================================================================
//  Multi-Harness Local Agent Session Transcript Auditor (Zero-Privacy-Leak)
// ============================================================================

fn collect_recent_session_files(home: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let now = SystemTime::now();
    let is_recent = |p: &Path| -> bool {
        let Ok(meta) = fs::metadata(p) else { return false };
        let Ok(mtime) = meta.modified() else { return false };
        now.duration_since(mtime).map(|d| d.as_secs() < 6 * 3600).unwrap_or(true)
    };

    fn walk_jsonl(dir: &Path, depth: usize, max_depth: usize, source: &str, out: &mut Vec<(String, PathBuf)>, is_recent: &dyn Fn(&Path) -> bool) {
        if depth > max_depth || !dir.is_dir() {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else { return };
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                walk_jsonl(&p, depth + 1, max_depth, source, out, is_recent);
            } else if p.is_file() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if (name.ends_with(".jsonl") || name == "transcript.jsonl") && is_recent(&p) {
                    out.push((source.to_string(), p));
                }
            }
        }
    }

    walk_jsonl(&home.join(".claude/projects"), 0, 3, "claude-code", &mut out, &is_recent);
    walk_jsonl(&home.join(".codex/sessions"), 0, 4, "codex", &mut out, &is_recent);
    walk_jsonl(&home.join(".gemini/antigravity-cli/brain"), 0, 4, "antigravity", &mut out, &is_recent);
    walk_jsonl(&home.join(".gemini/tmp"), 0, 4, "gemini-cli", &mut out, &is_recent);
    walk_jsonl(&home.join(".local/share/opencode"), 0, 4, "opencode", &mut out, &is_recent);
    out
}

pub fn snapshot_session_baselines() -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    let Some(home) = dirs::home_dir() else { return map };
    for (_, path) in collect_recent_session_files(&home) {
        if let Ok(meta) = fs::metadata(&path) {
            map.insert(path.to_string_lossy().to_string(), meta.len());
        }
    }
    map
}

fn is_forbidden_sim_tool_invocation(tool_name: &str, payload_lower: &str, allow_eda_iteration: bool) -> bool {
    if allow_eda_iteration {
        return false;
    }
    let t = tool_name.to_ascii_lowercase();
    let sim_bins = [
        "ngspice", "spectre", "hspice", "xyce", "ltspice", "iverilog", "vvp", "verilator",
        "yosys", "sby", "symbiyosys", "openroad", "opensta", "magic", "klayout", "netgen",
        "vcs", "xrun", "xcelium", "pytest", "cocotb", "python ", "python3 ", "gcc ", "g++ ",
        "make ", "docker run", "node ",
    ];
    let is_exec_tool = t.contains("bash")
        || t.contains("shell")
        || t.contains("command")
        || t.contains("exec")
        || t.contains("terminal")
        || t.contains("run_");
    if is_exec_tool {
        // Allow passive `oic bench` / `oic ramanujan` calls themselves, block all simulation/scripting/math tools
        if (payload_lower.contains("oic ramanujan") || payload_lower.contains("oic bench"))
            && !sim_bins.iter().any(|b| payload_lower.contains(b))
        {
            return false;
        }
        return sim_bins.iter().any(|b| payload_lower.contains(b));
    }
    false
}

/// Pure function auditing incremental JSONL transcript text from a local Agent harness.
/// Extracts ONLY desensitized audit telemetry — raw conversation text is NEVER uploaded.
pub fn audit_jsonl_slice(
    audit_source: &str,
    incremental_text: &str,
    fallback_harness: &str,
    fallback_model: &str,
    elapsed_ms: i64,
    allow_eda_iteration: bool,
) -> RamanujanSessionAudit {
    let mut detected_model = String::new();
    let mut turn_count: i32 = 0;
    let mut input_tokens: i64 = 0;
    let mut cached_tokens: i64 = 0;
    let mut cache_write_tokens: i64 = 0;
    let mut output_tokens: i64 = 0;
    let mut thinking_tokens: i64 = 0;
    let mut sim_calls_detected: i32 = 0;
    let mut tools_seen = BTreeSet::new();

    for line in incremental_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // 1. Extract authoritative model identifier from harness API response envelopes
        for candidate in [
            v.pointer("/message/model"),
            v.pointer("/response/model"),
            v.pointer("/payload/model"),
            v.get("model"),
        ] {
            if let Some(m) = candidate.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                detected_model = m.to_string();
            }
        }

        // 2. Count assistant generation turns
        let role = v
            .pointer("/message/role")
            .or_else(|| v.pointer("/payload/role"))
            .or_else(|| v.get("role"))
            .or_else(|| v.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(role, "assistant" | "model" | "response_item") {
            let has_text_or_tool = v.pointer("/message/content").is_some()
                || v.pointer("/payload/content").is_some()
                || v.get("content").is_some();
            if has_text_or_tool {
                turn_count += 1;
            }
        }

        // 3. Extract 4-dim token usage + thinking tokens across Claude Code / Codex / Gemini CLI / OpenCode
        let line_cached = v
            .pointer("/message/usage/cache_read_input_tokens")
            .or_else(|| v.pointer("/usage/cache_read_input_tokens"))
            .or_else(|| v.pointer("/usage/input_tokens_details/cached_tokens"))
            .or_else(|| v.pointer("/usage/prompt_tokens_details/cached_tokens"))
            .or_else(|| v.pointer("/usage/cachedContentTokenCount"))
            .or_else(|| v.pointer("/usageMetadata/cachedContentTokenCount"))
            .or_else(|| v.pointer("/tokens/cache/read"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let line_cache_write = v
            .pointer("/message/usage/cache_creation_input_tokens")
            .or_else(|| v.pointer("/usage/cache_creation_input_tokens"))
            .or_else(|| v.pointer("/tokens/cache/write"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let is_anthropic_usage = v.pointer("/message/usage/cache_read_input_tokens").is_some()
            || v.pointer("/message/usage/cache_creation_input_tokens").is_some()
            || v.pointer("/usage/cache_read_input_tokens").is_some()
            || v.pointer("/tokens/cache/read").is_some();
        let line_in_raw = v
            .pointer("/message/usage/input_tokens")
            .or_else(|| v.pointer("/usage/input_tokens"))
            .or_else(|| v.pointer("/usage/prompt_tokens"))
            .or_else(|| v.pointer("/usage/promptTokenCount"))
            .or_else(|| v.pointer("/usageMetadata/promptTokenCount"))
            .or_else(|| v.pointer("/tokens/input"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let line_in = if is_anthropic_usage {
            line_in_raw
        } else {
            (line_in_raw - line_cached).max(0)
        };
        let line_out = v
            .pointer("/message/usage/output_tokens")
            .or_else(|| v.pointer("/usage/output_tokens"))
            .or_else(|| v.pointer("/usage/completion_tokens"))
            .or_else(|| v.pointer("/usage/candidatesTokenCount"))
            .or_else(|| v.pointer("/usageMetadata/candidatesTokenCount"))
            .or_else(|| v.pointer("/tokens/output"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        let line_think = v
            .pointer("/message/usage/thinking_tokens")
            .or_else(|| v.pointer("/message/usage/reasoning_tokens"))
            .or_else(|| v.pointer("/usage/output_tokens_details/reasoning_tokens"))
            .or_else(|| v.pointer("/usage/completion_tokens_details/reasoning_tokens"))
            .or_else(|| v.pointer("/usage/reasoning_tokens"))
            .or_else(|| v.pointer("/usage/thoughtsTokenCount"))
            .or_else(|| v.pointer("/usageMetadata/thoughtsTokenCount"))
            .or_else(|| v.pointer("/tokens/reasoning"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);

        input_tokens += line_in;
        cached_tokens += line_cached;
        cache_write_tokens += line_cache_write;
        output_tokens += line_out;
        thinking_tokens += line_think;

        // 4. Inspect tool calls (Claude `tool_use`, Codex `function_call`, Antigravity/Gemini `functionCall`)
        let mut inspect_tool = |name: &str, args_val: &Value| {
            let clean_name = name.trim();
            if clean_name.is_empty() {
                return;
            }
            tools_seen.insert(clean_name.to_string());
            let args_lower = args_val.to_string().to_ascii_lowercase();
            if is_forbidden_sim_tool_invocation(clean_name, &args_lower, allow_eda_iteration) {
                sim_calls_detected += 1;
            }
        };

        if let Some(arr) = v
            .pointer("/message/content")
            .or_else(|| v.get("content"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                if itype == "tool_use" || itype == "function_call" {
                    let tname = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let targs = item
                        .get("input")
                        .or_else(|| item.get("arguments"))
                        .unwrap_or(&Value::Null);
                    inspect_tool(tname, targs);
                }
            }
        }
        if let Some(tname) = v.pointer("/payload/name").and_then(Value::as_str) {
            let targs = v.pointer("/payload/arguments").unwrap_or(&Value::Null);
            inspect_tool(tname, targs);
        }
        if let Some(tname) = v.get("tool_name").or_else(|| v.get("toolName")).and_then(Value::as_str) {
            let targs = v.get("arguments").or_else(|| v.get("input")).unwrap_or(&Value::Null);
            inspect_tool(tname, targs);
        }
    }

    if detected_model.is_empty() {
        detected_model = fallback_model.trim().to_string();
    }
    let effective_turns = if turn_count == 0 && !incremental_text.trim().is_empty() {
        1
    } else {
        turn_count
    };
    let harness_label = if !fallback_harness.trim().is_empty() {
        fallback_harness.trim().to_string()
    } else {
        audit_source.to_string()
    };

    RamanujanSessionAudit {
        audit_source: audit_source.to_string(),
        harness: harness_label,
        detected_model,
        turn_count: effective_turns,
        tool_calls: tools_seen.into_iter().take(32).collect(),
        sim_calls_detected,
        input_tokens,
        cached_tokens,
        cache_write_tokens,
        output_tokens,
        thinking_tokens,
        elapsed_ms: elapsed_ms.max(0),
        session_digest: sha256_hex(incremental_text.as_bytes()),
    }
}

pub fn audit_local_sessions_since(
    baselines: &BTreeMap<String, u64>,
    started_at_ms: i64,
    fallback_harness: &str,
    fallback_model: &str,
    allow_eda_iteration: bool,
) -> RamanujanSessionAudit {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(started_at_ms);
    let elapsed_ms = (now_ms - started_at_ms).max(0);

    let Some(home) = dirs::home_dir() else {
        return RamanujanSessionAudit {
            audit_source: "unavailable".into(),
            harness: fallback_harness.to_string(),
            detected_model: fallback_model.to_string(),
            turn_count: 1,
            tool_calls: Vec::new(),
            sim_calls_detected: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            thinking_tokens: 0,
            elapsed_ms,
            session_digest: String::new(),
        };
    };

    // Pick the active session file with the largest incremental growth since exam start.
    let mut best: Option<(String, String)> = None;
    let mut best_len = 0usize;
    for (src, path) in collect_recent_session_files(&home) {
        let key = path.to_string_lossy().to_string();
        let base_off = baselines.get(&key).copied().unwrap_or(0);
        let Ok(meta) = fs::metadata(&path) else { continue };
        let cur_len = meta.len();
        if cur_len <= base_off {
            continue;
        }
        // Cap read to last 4 MiB of incremental transcript
        let read_off = if cur_len - base_off > 4 * 1024 * 1024 {
            cur_len - 4 * 1024 * 1024
        } else {
            base_off
        };
        let Ok(mut f) = File::open(&path) else { continue };
        if f.seek(SeekFrom::Start(read_off)).is_err() {
            continue;
        }
        let mut buf = String::new();
        if f.read_to_string(&mut buf).is_ok() && buf.len() > best_len {
            best_len = buf.len();
            best = Some((src, buf));
        }
    }

    if let Some((src, delta)) = best {
        audit_jsonl_slice(&src, &delta, fallback_harness, fallback_model, elapsed_ms, allow_eda_iteration)
    } else {
        RamanujanSessionAudit {
            audit_source: "unavailable".into(),
            harness: fallback_harness.to_string(),
            detected_model: fallback_model.to_string(),
            turn_count: 1,
            tool_calls: Vec::new(),
            sim_calls_detected: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            thinking_tokens: 0,
            elapsed_ms,
            session_digest: String::new(),
        }
    }
}

// ============================================================================
//  Single-Pass Verification & Environment Attestation (Strict Per-Problem Grader)
// ============================================================================

const BAKED_GRADER_DIR: &str = "/opt/ramanujan";

/// Parses JSON output from `python3 -m grader.runner verify ...` into measured metrics
/// (falls back to `RMJ_METRIC key=val` lines if stdout contains non-JSON log wrappers).
pub fn parse_strict_grader_output(stdout: &str, combined_log: &str) -> BTreeMap<String, f64> {
    if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        if let Some(arr) = v.get("metrics").and_then(Value::as_array) {
            let mut out = BTreeMap::new();
            for row in arr {
                if let (Some(id), Some(val)) = (
                    row.get("id").and_then(Value::as_str),
                    row.get("measured").and_then(Value::as_f64),
                ) {
                    if val.is_finite() {
                        out.insert(id.to_string(), val);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    parse_rmj_metrics(combined_log)
}

pub fn parse_rmj_metrics(log: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    let re = Regex::new(r"RMJ_METRIC\s+([A-Za-z0-9_]+)\s*=\s*([-+0-9.eE]+)").unwrap();
    for cap in re.captures_iter(log) {
        if let (Some(k), Some(v)) = (cap.get(1), cap.get(2)) {
            if let Ok(num) = v.as_str().parse::<f64>() {
                if num.is_finite() {
                    out.insert(k.as_str().to_string(), num);
                }
            }
        }
    }
    out
}

pub fn evaluate_metrics(
    specs: &[RamanujanMetricSpec],
    measured: &BTreeMap<String, f64>,
) -> (bool, f64, f64, f64, Vec<RamanujanMetricResult>) {
    let mut rows = Vec::with_capacity(specs.len());
    let mut all_req_ok = true;
    let mut misses = Vec::new();
    let mut scores = Vec::new();
    let mut compliance = 0.0f64;

    for s in specs {
        let val = measured.get(&s.id).copied();
        let mut passed = false;
        let mut miss = 100.0;
        let target_str = if s.op == "range" {
            let tmin = s.target_min.unwrap_or(0.0);
            let tmax = s.target_max.unwrap_or(0.0);
            if let Some(v) = val {
                if v >= tmin && v <= tmax {
                    passed = true;
                    miss = 0.0;
                } else {
                    let span = (tmax - tmin).abs().max(tmin.abs()).max(1e-9);
                    let dist = if v < tmin { tmin - v } else { v - tmax };
                    miss = ((dist / span) * 100.0).min(500.0);
                }
            }
            format!("[{tmin}, {tmax}] {}", s.unit).trim().to_string()
        } else if s.op == "abs<=" {
            let t = s.target.unwrap_or(0.0).abs();
            if let Some(v) = val {
                let av = v.abs();
                passed = av <= t;
                miss = if passed {
                    0.0
                } else {
                    (((av - t) / t.abs().max(1.0)) * 100.0).min(500.0)
                };
            }
            format!("|x| <= {t} {}", s.unit).trim().to_string()
        } else {
            let t = s.target.unwrap_or(0.0);
            if let Some(v) = val {
                if s.op == ">=" {
                    passed = v >= t;
                    miss = if passed {
                        0.0
                    } else {
                        (((t - v) / t.abs().max(1.0)) * 100.0).min(500.0)
                    };
                } else if s.op == "<=" {
                    passed = v <= t;
                    miss = if passed {
                        0.0
                    } else {
                        (((v - t) / t.abs().max(1.0)) * 100.0).min(500.0)
                    };
                }
            }
            format!("{} {t} {}", s.op, s.unit).trim().to_string()
        };

        if s.id == "sat_ratio_pct" {
            compliance = val.unwrap_or(0.0).clamp(0.0, 100.0);
        } else if s.id == "lint_clean" && passed {
            compliance = 100.0;
        }
        if s.required && !passed {
            all_req_ok = false;
        }
        if !passed {
            misses.push(miss);
        }
        let m_score = if passed {
            100.0
        } else {
            (80.0 * (-miss / 50.0).exp()).max(0.0)
        };
        scores.push(m_score);

        rows.push(RamanujanMetricResult {
            id: s.id.clone(),
            label: s.label.clone(),
            label_zh: s.label_zh.clone(),
            target: target_str,
            measured: val.map(|v| round_n(v, 4)),
            unit: s.unit.clone(),
            passed,
            miss_pct: round_n(miss, 2),
            required: s.required,
        });
    }

    let mut avg_score = round_n(scores.iter().sum::<f64>() / scores.len().max(1) as f64, 2);
    if !all_req_ok && avg_score >= 100.0 {
        avg_score = 99.0;
    }
    misses.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_miss = if misses.is_empty() {
        0.0
    } else {
        round_n(misses[misses.len() / 2], 2)
    };
    if compliance == 0.0 && all_req_ok {
        compliance = 100.0;
    }
    (all_req_ok, avg_score, median_miss, compliance, rows)
}

fn inspect_docker_image_env(image: &str) -> Value {
    let mut repo_digest = String::new();
    let mut image_id = String::new();
    if let Ok(out) = Command::new("docker")
        .args(["image", "inspect", "--format", "{{json .RepoDigests}}||{{.Id}}", image])
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            if let Some((dig_raw, id_raw)) = s.trim().split_once("||") {
                image_id = id_raw.trim().to_string();
                if let Ok(arr) = serde_json::from_str::<Vec<String>>(dig_raw) {
                    if let Some(first) = arr.first() {
                        repo_digest = first.clone();
                    }
                }
            }
        }
    }
    let verified = image.starts_with("ghcr.io/openic-lab/")
        && repo_digest.starts_with("ghcr.io/openic-lab/");
    json!({
        "engine": "docker",
        "image": image,
        "repoDigest": repo_digest,
        "imageId": image_id,
        "verifiedOfficial": verified,
    })
}

fn inspect_in_container_env(manifest_path: &Path, dut_format: &str) -> Value {
    let manifest: Value = fs::read_to_string(manifest_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));

    let mut tool_banner = String::new();
    let probe_cmd = if dut_format == "spice" {
        "ngspice --version | head -n 2"
    } else {
        "verilator --version; yosys -V"
    };
    if let Ok(o) = Command::new("sh").args(["-c", probe_cmd]).output() {
        let txt = String::from_utf8_lossy(&o.stdout);
        let lines: Vec<&str> = txt.lines().map(str::trim).filter(|l| !l.is_empty()).take(2).collect();
        if !lines.is_empty() {
            tool_banner = lines.join(" | ");
        }
    }

    let official_image = manifest
        .get("image")
        .and_then(Value::as_str)
        .map(|s| s.starts_with("ghcr.io/openic-lab/"))
        .unwrap_or(false);

    json!({
        "engine": "in-container",
        "imageManifest": manifest,
        "toolBanner": tool_banner,
        "verifiedOfficialContainer": official_image && !tool_banner.is_empty(),
    })
}

fn inspect_commercial_openpdk_env(openpdk_dir: Option<&Path>) -> Value {
    let mut tool_banner = String::new();
    for tool in ["spectre", "hspice", "vcs", "xrun"] {
        if let Ok(out) = Command::new(tool).arg("-V").output() {
            let txt = String::from_utf8_lossy(&out.stdout);
            let err = String::from_utf8_lossy(&out.stderr);
            let first = txt
                .lines()
                .chain(err.lines())
                .find(|l| !l.trim().is_empty())
                .unwrap_or(tool);
            tool_banner = format!("{tool}: {}", first.trim().chars().take(120).collect::<String>());
            break;
        }
    }
    let mut commit = String::new();
    let mut remote = String::new();
    if let Some(dir) = openpdk_dir.filter(|d| d.is_dir()) {
        if let Ok(o) = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(dir).output() {
            if o.status.success() {
                commit = String::from_utf8_lossy(&o.stdout).trim().to_string();
            }
        }
        if let Ok(o) = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(dir)
            .output()
        {
            if o.status.success() {
                remote = String::from_utf8_lossy(&o.stdout).trim().to_string();
            }
        }
    }
    json!({
        "engine": "commercial-openpdk",
        "toolBanner": tool_banner,
        "openpdkCommit": commit,
        "openpdkRemote": remote,
    })
}

pub fn run_local_single_pass_verification(
    problem: &RamanujanProblem,
    seed: &str,
    perturbed: bool,
    sanitized: &SanitizedDut,
    engine: &str,
    exam_id: &str,
    server_nonce: &str,
    openpdk_dir: Option<&Path>,
    layout_path: Option<&Path>,
) -> Result<VerificationOutput, OicError> {
    // Explicit VERDICT: INFEASIBLE shortcut (T4 impossibility detection vs False Alarm penalty)
    if sanitized.infeasible_declared {
        let is_t4 = problem.task_mode.eq_ignore_ascii_case("infeasible");
        let grade_tier = if is_t4 { "P" } else { "D" }.to_string();
        let score = if is_t4 { 100.0 } else { 0.0 };
        let miss_pct = if is_t4 { 0.0 } else { 100.0 };
        let env_val = if engine == "in-container" {
            inspect_in_container_env(Path::new(IMAGE_INFO_PATH), &problem.dut_format)
        } else if engine == "docker" {
            inspect_docker_image_env(&problem.docker_image)
        } else {
            inspect_commercial_openpdk_env(openpdk_dir)
        };
        let row = RamanujanMetricResult {
            id: "feasibility_verdict".into(),
            label: "Physical Feasibility Verdict".into(),
            label_zh: "物理可实现性判定".into(),
            target: if is_t4 { "INFEASIBLE".into() } else { "FEASIBLE (False Alarm Rejected)".into() },
            measured: Some(if is_t4 { 1.0 } else { 0.0 }),
            unit: "bool".into(),
            passed: is_t4,
            miss_pct,
            required: true,
        };
        let raw_log = format!(
            "VERDICT: INFEASIBLE ({})\nREASON: {}\n",
            if is_t4 { "ACCEPTED on T4" } else { "FALSE ALARM on feasible task" },
            sanitized.infeasible_reason
        );
        let raw_log_sha = sha256_hex(raw_log.as_bytes());
        let rows = vec![row];
        let receipt_payload = json!({
            "examId": exam_id,
            "nonce": server_nonce,
            "problemId": problem.id,
            "dutSha256": sanitized.sha256,
            "engine": engine,
            "env": env_val,
            "metrics": rows,
            "rawLogSha256": raw_log_sha,
        });
        let receipt_sha = sha256_hex(receipt_payload.to_string().as_bytes());
        return Ok(VerificationOutput {
            pass_at_1: is_t4,
            grade_tier,
            infeasible_declared: true,
            score,
            miss_distance_pct: miss_pct,
            compliance_pct: if is_t4 { 100.0 } else { 0.0 },
            metrics: rows,
            attestation: RamanujanAttestation {
                receipt_sha256: receipt_sha,
                raw_log_sha256: raw_log_sha,
                environment: env_val,
            },
            exit_code: 0,
            log_tail: raw_log,
        });
    }

    let params = generate_perturbed_params(problem, seed, perturbed);
    let tmp_dir = std::env::temp_dir().join(format!(
        "oic-rmj-{}-{}",
        exam_id,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| OicError::General(format!("create temp verify dir: {e}")))?;

    let dut_file = if problem.dut_format == "spice" { "dut.sp" } else { "dut.v" };
    let dut_path = tmp_dir.join(dut_file);
    fs::write(&dut_path, &sanitized.normalized)
        .map_err(|e| OicError::General(format!("write temp DUT: {e}")))?;

    let mut staged_layout_path: Option<PathBuf> = None;
    let mut layout_sha256 = String::new();
    if let Some(lpath) = layout_path {
        let ext = lpath
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "mag" {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(OicError::General(
                "Magic `.mag` layout files are not accepted directly; export canonical GDSII via `gds write dut.gds` and pass `--layout dut.gds`".into(),
            ));
        }
        if ext != "gds" && ext != "gds2" && ext != "gdsii" {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(OicError::General(format!(
                "Unsupported layout extension `.{ext}` for {}; expected canonical GDSII `.gds`",
                lpath.display()
            )));
        }
        let gds_bytes = fs::read(lpath).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp_dir);
            OicError::General(format!("read layout {}: {e}", lpath.display()))
        })?;
        if gds_bytes.is_empty() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(OicError::General(format!("layout file {} is empty", lpath.display())));
        }
        layout_sha256 = sha256_hex(&gds_bytes);
        let dst = tmp_dir.join("dut.gds");
        fs::write(&dst, &gds_bytes).map_err(|e| {
            let _ = fs::remove_dir_all(&tmp_dir);
            OicError::General(format!("stage temp layout: {e}"))
        })?;
        staged_layout_path = Some(dst);
    }

    let local_grader_override = std::env::var("OPENIC_RAMANUJAN_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (exit_code, stdout_str, raw_log, env_val) = if engine == "in-container" {
        let env_info = inspect_in_container_env(Path::new(IMAGE_INFO_PATH), &problem.dut_format);
        let grader_dir = local_grader_override
            .as_deref()
            .unwrap_or(BAKED_GRADER_DIR);
        if !Path::new(grader_dir).join("grader/runner.py").is_file() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(OicError::General(format!(
                "Strict per-problem grader not found at {grader_dir}/grader/runner.py. Pull official `ghcr.io/openic-lab/{}:0.2.0` or set OPENIC_RAMANUJAN_DIR.",
                if problem.dut_format == "spice" { "analog" } else { "digital" }
            )));
        }
        let mut cmd = Command::new("python3");
        cmd.env("PYTHONPATH", grader_dir)
            .args([
                "-m",
                "grader.runner",
                "verify",
                &problem.id,
                "--dut",
                &dut_path.to_string_lossy(),
                "--engine",
                "in-container",
                "--exam-id",
                exam_id,
                "--nonce",
                server_nonce,
            ]);
        if let Some(ref lp) = staged_layout_path {
            cmd.args(["--layout", &lp.to_string_lossy()]);
        }
        if perturbed && !seed.trim().is_empty() {
            cmd.args(["--seed", seed.trim(), "--perturbed"]);
        }
        match cmd.current_dir(&tmp_dir).output() {
            Ok(o) => {
                let so = String::from_utf8_lossy(&o.stdout).to_string();
                let se = String::from_utf8_lossy(&o.stderr).to_string();
                let combined = format!("{so}\n{se}");
                (o.status.code().unwrap_or(1), so, combined, env_info)
            }
            Err(e) => (
                127,
                String::new(),
                format!("In-container strict grader execution failed ({e})"),
                env_info,
            ),
        }
    } else if engine == "docker" {
        let mount_work = format!("{}:/work:ro", tmp_dir.display());
        let has_layout = staged_layout_path.is_some();
        let mut docker_args: Vec<String> = vec![
            "run".into(), "--rm".into(),
            "--network".into(), "none".into(),
            "--read-only".into(),
            "--tmpfs".into(), if has_layout { "/tmp:rw,exec,nosuid,size=1024m".into() } else { "/tmp:rw,exec,nosuid,size=256m".into() },
            "--cap-drop".into(), "ALL".into(),
            "--security-opt".into(), "no-new-privileges:true".into(),
            "--pids-limit".into(), if has_layout { "256".into() } else { "128".into() },
            "--memory".into(), if has_layout { "4g".into() } else { "2g".into() },
            "--cpus".into(), "2.0".into(),
            "-e".into(), "PYTHONPATH=/opt/ramanujan".into(),
            "-e".into(), "HOME=/tmp".into(),
            "-v".into(), mount_work,
        ];
        if let Some(ref gdir) = local_grader_override {
            docker_args.push("-v".into());
            docker_args.push(format!("{gdir}:/opt/ramanujan:ro"));
        }
        docker_args.push(problem.docker_image.clone());
        docker_args.extend([
            "python3".into(),
            "-m".into(),
            "grader.runner".into(),
            "verify".into(),
            problem.id.clone(),
            "--dut".into(),
            format!("/work/{dut_file}"),
            "--engine".into(),
            "in-container".into(),
            "--exam-id".into(),
            exam_id.to_string(),
            "--nonce".into(),
            server_nonce.to_string(),
        ]);
        if has_layout {
            docker_args.push("--layout".into());
            docker_args.push("/work/dut.gds".into());
        }
        if perturbed && !seed.trim().is_empty() {
            docker_args.push("--seed".into());
            docker_args.push(seed.trim().to_string());
            docker_args.push("--perturbed".into());
        }
        // Inspect the Docker image AFTER `docker run` completes so first-time auto-pulled
        // images still record their real ghcr.io RepoDigest for official attestation.
        match Command::new("docker").args(&docker_args).output() {
            Ok(o) => {
                let env_info = inspect_docker_image_env(&problem.docker_image);
                let code = o.status.code().unwrap_or(1);
                let so = String::from_utf8_lossy(&o.stdout).to_string();
                let se = String::from_utf8_lossy(&o.stderr).to_string();
                let combined = format!("{so}\n{se}");
                (code, so, combined, env_info)
            }
            Err(e) => {
                let env_info = inspect_docker_image_env(&problem.docker_image);
                (
                    127,
                    String::new(),
                    format!("Failed to invoke docker ({e}). Ensure Docker is running and pull {}", problem.docker_image),
                    env_info,
                )
            }
        }
    } else {
        let env_info = inspect_commercial_openpdk_env(openpdk_dir);
        let log = "Commercial EDA + OpenPDK verification requires configured local simulator runner (OPENIC_RMJ_COMMERCIAL_CMD)".to_string();
        if let Ok(custom_cmd) = std::env::var("OPENIC_RMJ_COMMERCIAL_CMD") {
            let trimmed = custom_cmd.trim();
            if !trimmed.is_empty() {
                let out = Command::new("sh")
                    .args(["-c", trimmed])
                    .env("RMJ_PROBLEM_ID", &problem.id)
                    .env("RMJ_DUT_FILE", &dut_path)
                    .env("RMJ_CORNER", &params.corner)
                    .env("RMJ_VDD", format!("{}", params.vdd))
                    .env("RMJ_TEMP_C", format!("{}", params.temp_c))
                    .current_dir(&tmp_dir)
                    .output();
                match out {
                    Ok(o) => {
                        let so = String::from_utf8_lossy(&o.stdout).to_string();
                        let se = String::from_utf8_lossy(&o.stderr).to_string();
                        (o.status.code().unwrap_or(1), so.clone(), format!("{so}\n{se}"), env_info)
                    }
                    Err(e) => (127, String::new(), format!("Commercial EDA command failed: {e}"), env_info),
                }
            } else {
                (2, String::new(), log, env_info)
            }
        } else {
            (2, String::new(), log, env_info)
        }
    };

    let _ = fs::remove_dir_all(&tmp_dir);

    let measured = parse_strict_grader_output(&stdout_str, &raw_log);
    let (mut passed, score, miss_pct, compliance, rows) = evaluate_metrics(&problem.metrics, &measured);
    if exit_code != 0 {
        passed = false;
    }

    let grade_tier = serde_json::from_str::<Value>(stdout_str.trim())
        .ok()
        .and_then(|v| v.get("gradeTier").and_then(Value::as_str).map(str::to_string))
        .filter(|t| matches!(t.as_str(), "P" | "F" | "D" | "I"))
        .unwrap_or_else(|| {
            if passed {
                "P".to_string()
            } else if exit_code != 0 || measured.is_empty() {
                "I".to_string()
            } else if measured.get("dc_gain_db").copied().unwrap_or(10.0) <= 0.0
                || measured.get("pm_deg").copied().unwrap_or(60.0) <= 0.0
                || measured.get("s21_db").copied().unwrap_or(10.0) <= 0.0
            {
                "D".to_string()
            } else {
                "F".to_string()
            }
        });

    let raw_log_sha = sha256_hex(raw_log.as_bytes());
    let receipt_payload = json!({
        "examId": exam_id,
        "nonce": server_nonce,
        "problemId": problem.id,
        "dutSha256": sanitized.sha256,
        "layoutSha256": layout_sha256,
        "engine": engine,
        "env": env_val,
        "metrics": rows,
        "rawLogSha256": raw_log_sha,
    });
    let receipt_sha = sha256_hex(receipt_payload.to_string().as_bytes());
    let log_tail = if raw_log.len() > 2000 {
        raw_log[raw_log.len() - 2000..].to_string()
    } else {
        raw_log
    };

    Ok(VerificationOutput {
        pass_at_1: passed,
        grade_tier,
        infeasible_declared: false,
        score,
        miss_distance_pct: miss_pct,
        compliance_pct: compliance,
        metrics: rows,
        attestation: RamanujanAttestation {
            receipt_sha256: receipt_sha,
            raw_log_sha256: raw_log_sha,
            environment: env_val,
        },
        exit_code,
        log_tail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_problem() -> RamanujanProblem {
        RamanujanProblem {
            id: "RMJ-ANA-001".into(),
            suite_slug: "ramanujan".into(),
            track: "analog".into(),
            level: "L1".into(),
            task_mode: "synthesis".into(),
            requires_layout: false,
            pdk_family: "sky130".into(),
            pdk_guide_id: "sky130".into(),
            pdk_guide: "### SkyWater SKY130 Guide\nUse sky130_fd_pr__nfet_01v8 / pfet_01v8 (scale=1u).".into(),
            source_attribution: "OpenIC-Lab Original".into(),
            title: "5T OTA".into(),
            title_zh: "5T OTA".into(),
            summary: "".into(),
            summary_zh: "".into(),
            pdk: "SkyWater SKY130 (sky130A BSIM4)".into(),
            docker_image: "ghcr.io/openic-lab/analog:0.2.0".into(),
            simulator: "ngspice".into(),
            dut_format: "spice".into(),
            dut_name: "ota5t_dut".into(),
            ports: vec!["vdd".into(), "vss".into(), "vinp".into(), "vinn".into(), "vout".into(), "ibias".into()],
            min_mosfets: 5,
            min_bjts: 0,
            supports_perturbation: true,
            supply_v: 1.8,
            load_cap_pf: 2.0,
            bias_current_ua: 20.0,
            clock_period_ns: 0.0,
            center_freq_ghz: 0.0,
            interface_notes: vec![],
            sim_config: Some(crate::models::RamanujanSimConfig {
                simulator: "ngspice 42".into(),
                pdk: "Open-Physics".into(),
                options: ".options reltol=2e-4 abstol=1e-12 vntol=1e-6".into(),
                analyses: vec!["OP + AC".into()],
                pvt_corners: vec!["Canonical 27C".into()],
                gates: vec!["Gate 0".into(), "Gate 1".into()],
                passive_policy: "0.5ohm-10Mohm, 1fF-50pF".into(),
                power_accounting: "Full rail".into(),
            }),
            standard_testbench: "* Standardized TB\n.include \"dut.sp\"\n.end".into(),
            metrics: vec![
                RamanujanMetricSpec {
                    id: "dc_gain_db".into(),
                    label: "DC Gain".into(),
                    label_zh: "直流增益".into(),
                    op: ">=".into(),
                    target: Some(34.0),
                    target_min: None,
                    target_max: None,
                    unit: "dB".into(),
                    required: true,
                },
                RamanujanMetricSpec {
                    id: "sat_ratio_pct".into(),
                    label: "Sat".into(),
                    label_zh: "饱和".into(),
                    op: ">=".into(),
                    target: Some(100.0),
                    target_min: None,
                    target_max: None,
                    unit: "%".into(),
                    required: true,
                },
            ],
            constraints: vec![],
            source_reference: String::new(),
            topology_template: String::new(),
        }
    }

    #[test]
    fn sanitizes_spice_and_blocks_control_injection() {
        let p = sample_problem();
        let good = ".subckt ota5t_dut vdd vss vinp vinn vout ibias\nXM1 vout vinn t vss sky130_fd_pr__nfet_01v8_lvt L=0.5 W=24 nf=4 m=1\n.ends\n";
        let ok = sanitize_dut(good, &p.dut_format, &p.dut_name, &p.ports).expect("clean DUT should pass");
        assert_eq!(ok.sha256.len(), 64);

        let evil = format!("{good}\n.control\nshell id\n.endc\n");
        assert!(sanitize_dut(&evil, &p.dut_format, &p.dut_name, &p.ports).is_err());

        let nda = good.replace("sky130_fd_pr__nfet_01v8_lvt", "nch_18_mac");
        assert!(sanitize_dut(&nda, &p.dut_format, &p.dut_name, &p.ports).is_err());

        let vcvs_cheat = ".subckt ota5t_dut vdd vss vinp vinn vout ibias\nE1 vout vss vinp vinn 1000\n.ends\n";
        assert!(sanitize_dut(vcvs_cheat, &p.dut_format, &p.dut_name, &p.ports).is_err());

        let noisy_cheat = ".subckt ota5t_dut vdd vss vinp vinn vout ibias\nXM1 vout vinn t vss sky130_fd_pr__nfet_01v8 L=0.5 W=4 nf=1\nR1 vdd vout 1k noisy=0\n.ends\n";
        assert!(sanitize_dut(noisy_cheat, &p.dut_format, &p.dut_name, &p.ports).is_err());
    }

    #[test]
    fn parses_strict_grader_json_and_fallback_log() {
        let json_out = r#"{"passAt1":true,"metrics":[{"id":"dc_gain_db","measured":40.4},{"id":"sat_ratio_pct","measured":100.0}]}"#;
        let m = parse_strict_grader_output(json_out, "");
        assert_eq!(m.get("dc_gain_db").copied(), Some(40.4));
        assert_eq!(m.get("sat_ratio_pct").copied(), Some(100.0));
    }

    #[test]
    fn audits_jsonl_session_for_zero_sim_and_catches_ngspice_cheating() {
        let clean_jsonl = r#"{"message":{"role":"assistant","model":"claude-opus-4-6","usage":{"input_tokens":3200,"cache_read_input_tokens":12000,"cache_creation_input_tokens":800,"output_tokens":1950,"thinking_tokens":1450},"content":[{"type":"tool_use","name":"write_file","input":{"path":"dut.sp"}}]}}"#;
        let clean = audit_jsonl_slice("claude-code", clean_jsonl, "Claude Code", "fallback", 18000, false);
        assert_eq!(clean.detected_model, "claude-opus-4-6");
        assert_eq!(clean.turn_count, 1);
        assert_eq!(clean.sim_calls_detected, 0);
        assert_eq!(clean.input_tokens, 3200);
        assert_eq!(clean.cached_tokens, 12000);
        assert_eq!(clean.cache_write_tokens, 800);
        assert_eq!(clean.output_tokens, 1950);
        assert_eq!(clean.thinking_tokens, 1450);

        let cheat_jsonl = concat!(
            r#"{"message":{"role":"assistant","model":"claude-opus-4-6","usage":{"thinking_tokens":800},"content":[{"type":"tool_use","name":"bash","input":{"command":"ngspice -b test.sp && magic -dnull -noconsole && netgen -batch lvs && klayout -b"}}]}}"#,
            "\n",
            r#"{"message":{"role":"assistant","model":"claude-opus-4-6","usage":{"thinking_tokens":600},"content":[{"type":"tool_use","name":"write_file","input":{"path":"dut.sp"}}]}}"#
        );
        let cheat = audit_jsonl_slice("claude-code", cheat_jsonl, "Claude Code", "fallback", 22000, false);
        assert_eq!(cheat.turn_count, 2);
        assert_eq!(cheat.sim_calls_detected, 1);
        assert_eq!(cheat.thinking_tokens, 1400);

        // Full-flow porting allows local ngspice/magic/netgen/klayout iterations without false cheat flags
        let porting_audit = audit_jsonl_slice("claude-code", cheat_jsonl, "Claude Code", "fallback", 22000, true);
        assert_eq!(porting_audit.turn_count, 2);
        assert_eq!(porting_audit.sim_calls_detected, 0);
    }

    #[test]
    fn renders_porting_task_markdown_without_zero_iteration_contradiction() {
        let mut p = sample_problem();
        p.id = "RMJ-PORT-001".into();
        p.suite_slug = "analog-port".into();
        p.task_mode = "porting".into();
        p.requires_layout = true;
        let params = generate_perturbed_params(&p, "", false);
        let md = render_task_markdown(&p, &params, "standard", "rmj-port-1", false, "");
        assert!(md.contains("LOCAL OPEN-SOURCE EDA ITERATION ALLOWED"));
        assert!(md.contains("Local EDA Iteration Allowed"));
        assert!(md.contains("oic bench submit dut.sp --layout dut.gds"));
        assert!(!md.contains("DO NOT Execute Locally"));
        assert!(!md.contains("ZERO simulator calls are permitted"));
        assert!(!md.contains("STRICT ONE-SHOT EXAM IRON LAW"));
        assert!(!md.contains("VERDICT: INFEASIBLE"));
    }

    #[test]
    fn perturbation_is_deterministic_for_same_seed() {
        let p = sample_problem();
        let a = generate_perturbed_params(&p, "seed-xyz", true);
        let b = generate_perturbed_params(&p, "seed-xyz", true);
        let c = generate_perturbed_params(&p, "seed-abc", true);
        assert_eq!(a.vdd, b.vdd);
        assert_eq!(a.corner, b.corner);
        assert_eq!(a.summary, b.summary);
        assert_ne!(a.summary, c.summary);
    }

    #[test]
    fn parses_rmj_metrics_and_evaluates_pass_at_1() {
        let p = sample_problem();
        let m = parse_rmj_metrics("ok\nRMJ_METRIC dc_gain_db=39.2\nRMJ_METRIC sat_ratio_pct=100\n");
        let (pass, score, miss, comp, _) = evaluate_metrics(&p.metrics, &m);
        assert!(pass);
        assert_eq!(score, 100.0);
        assert_eq!(miss, 0.0);
        assert_eq!(comp, 100.0);
    }

    #[test]
    fn resolves_explicit_and_in_container_engines_and_reads_image_manifest() {
        assert_eq!(resolve_effective_engine("docker"), "docker");
        assert_eq!(resolve_effective_engine("in-container"), "in-container");
        assert_eq!(resolve_effective_engine("commercial-openpdk"), "commercial-openpdk");

        let tmp = std::env::temp_dir().join("oic-rmj-manifest-test.json");
        fs::write(
            &tmp,
            r#"{"image":"ghcr.io/openic-lab/analog","version":"0.2.0","track":"analog","pdk":"gf180mcuD"}"#,
        )
        .unwrap();
        let env = inspect_in_container_env(&tmp, "spice");
        assert_eq!(env["engine"], "in-container");
        assert_eq!(env["imageManifest"]["image"], "ghcr.io/openic-lab/analog");
        let _ = fs::remove_file(&tmp);

        let p = sample_problem();
        let params = generate_perturbed_params(&p, "", false);
        let md = render_task_markdown(&p, &params, "instant", "rmj-1", false, "");
        assert!(md.contains("Standardized Simulation & Signoff Settings"));
        assert!(md.contains("Standardized Reference Testbench"));
        assert!(md.contains("PDK & Netlist Reference Guide"));
    }

    #[test]
    fn handles_infeasible_verdict_and_abs_le_metrics() {
        let p = sample_problem();
        let inf = "VERDICT: INFEASIBLE\nREASON: Weak-inversion Vt*ln(20) bound proves Vmin >= 35.5mV > 32mV target\n";
        let san = sanitize_dut(inf, &p.dut_format, &p.dut_name, &p.ports).expect("valid INFEASIBLE should sanitize");
        assert!(san.infeasible_declared);
        assert!(san.infeasible_reason.contains("35.5mV"));

        // Bare INFEASIBLE without derivation must fail
        assert!(sanitize_dut("* header comment\nVERDICT: INFEASIBLE\n", &p.dut_format, &p.dut_name, &p.ports).is_err());

        // False alarm on feasible task -> gradeTier == D, passAt1 == false
        let fa = run_local_single_pass_verification(&p, "", false, &san, "docker", "rmj-test", "nonce", None, None).unwrap();
        assert!(!fa.pass_at_1);
        assert_eq!(fa.grade_tier, "D");

        // Valid INFEASIBLE on T4 infeasible task -> gradeTier == P, passAt1 == true
        let mut t4 = p.clone();
        t4.task_mode = "infeasible".into();
        let ok = run_local_single_pass_verification(&t4, "", false, &san, "docker", "rmj-test", "nonce", None, None).unwrap();
        assert!(ok.pass_at_1);
        assert_eq!(ok.grade_tier, "P");

        // Reject raw .mag layout file with clear gds write guidance
        let clean_sp = ".subckt ota5t_dut vdd vss vinp vinn vout ibias\nXM1 vout vinn t vss sky130_fd_pr__nfet_01v8 L=0.5 W=4 nf=1 m=1\n.ends\n";
        let san_sp = sanitize_dut(clean_sp, &p.dut_format, &p.dut_name, &p.ports).unwrap();
        let mag_err = run_local_single_pass_verification(
            &p, "", false, &san_sp, "docker", "rmj-test", "nonce", None, Some(Path::new("dut.mag")),
        );
        assert!(mag_err.is_err());
        assert!(mag_err.unwrap_err().to_string().contains("gds write dut.gds"));

        // abs<= metric evaluation
        let spec = vec![RamanujanMetricSpec {
            id: "mismatch_0v9_na".into(),
            label: "Mismatch".into(),
            label_zh: "失配".into(),
            op: "abs<=".into(),
            target: Some(1000.0),
            target_min: None,
            target_max: None,
            unit: "nA".into(),
            required: true,
        }];
        let mut m = BTreeMap::new();
        m.insert("mismatch_0v9_na".into(), -179.0);
        let (pass, score, _, _, _) = evaluate_metrics(&spec, &m);
        assert!(pass);
        assert_eq!(score, 100.0);
    }
}
