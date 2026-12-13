//! `cc-switch`-inspired 13-Agent Harness Matrix, Base-Model Penetrating Probe,
//! Workspace MCP/Hooks/Skills Auto-Configurator, and Mid-Run Context Sync.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;
use serde_json::json;

use crate::client::ApiClient;
use crate::config::{
    find_workspace_run, save_workspace_run_at, write_readonly_plan_markdown, WorkspaceRunState,
};
use crate::e2ee;
use crate::models::{AgentChannelMessage, OicError};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub cli_binary: &'static str,
    pub supports_mcp: bool,
    pub supports_claude_channel: bool,
    pub hook_mechanism: &'static str,
    pub config_hint: &'static str,
}

pub const SUPPORTED_HARNESSES: &[HarnessDescriptor] = &[
    HarnessDescriptor {
        id: "claude-code",
        display_name: "Claude Code",
        cli_binary: "claude",
        supports_mcp: true,
        supports_claude_channel: true,
        hook_mechanism: ".claude/settings.local.json (PostToolUse + claude/channel)",
        config_hint: "~/.claude.json",
    },
    HarnessDescriptor {
        id: "codex",
        display_name: "Codex",
        cli_binary: "codex",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".codex/hooks.json (PostToolUse)",
        config_hint: "~/.codex/config.toml",
    },
    HarnessDescriptor {
        id: "gemini-cli",
        display_name: "Gemini CLI",
        cli_binary: "gemini",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".gemini/settings.json (AfterTool)",
        config_hint: "~/.gemini/settings.json",
    },
    HarnessDescriptor {
        id: "grok-build",
        display_name: "Grok Build",
        cli_binary: "grok",
        supports_mcp: true,
        supports_claude_channel: true,
        hook_mechanism: ".claude/settings.local.json (Claude-compatible Hooks + Channel)",
        config_hint: "~/.grok/",
    },
    HarnessDescriptor {
        id: "opencode",
        display_name: "OpenCode",
        cli_binary: "opencode",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".opencode/plugin/openic-sync.mjs (tool.execute.after)",
        config_hint: "~/.config/opencode/opencode.json",
    },
    HarnessDescriptor {
        id: "openclaw",
        display_name: "OpenClaw",
        cli_binary: "openclaw",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".agents/skills/openic/SKILL.md + MCP",
        config_hint: "~/.openclaw/",
    },
    HarnessDescriptor {
        id: "hermes",
        display_name: "Hermes",
        cli_binary: "hermes",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".agents/skills/openic/SKILL.md + MCP",
        config_hint: "~/.hermes/config.yaml",
    },
    HarnessDescriptor {
        id: "pi",
        display_name: "Pi",
        cli_binary: "pi",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".mcp.json + .agents/skills/openic/SKILL.md",
        config_hint: "~/.pi/agent/models.json",
    },
    HarnessDescriptor {
        id: "oh-my-pi",
        display_name: "Oh My Pi",
        cli_binary: "omp",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".mcp.json + .agents/skills/openic/SKILL.md",
        config_hint: "~/.omp/",
    },
    HarnessDescriptor {
        id: "minimax-code",
        display_name: "MiniMax Code",
        cli_binary: "mcode",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".mcp.json + .agents/skills/openic/SKILL.md",
        config_hint: "~/.mcode/",
    },
    HarnessDescriptor {
        id: "kimi-code",
        display_name: "Kimi Code",
        cli_binary: "kimi",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".agents/skills/openic/SKILL.md + MCP",
        config_hint: "~/.kimi/config.toml",
    },
    HarnessDescriptor {
        id: "deepseek-harness",
        display_name: "DeepSeek Harness",
        cli_binary: "deepseek",
        supports_mcp: true,
        supports_claude_channel: true,
        hook_mechanism: "Host shell Hooks (e.g. claude_bypass / cc-switch) + CLI Piggyback",
        config_hint: "ANTHROPIC_BASE_URL / DEEPSEEK_API_KEY",
    },
    HarnessDescriptor {
        id: "antigravity",
        display_name: "Antigravity",
        cli_binary: "agy",
        supports_mcp: true,
        supports_claude_channel: false,
        hook_mechanism: ".agents/skills/openic/SKILL.md + Native MCP",
        config_hint: "~/.gemini/antigravity-cli/",
    },
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedRuntime {
    pub harness_id: String,
    pub runner_name: String,
    pub harness_with_eda: String,
    pub model_name: String,
    pub auto_agent_slug: String,
    pub eda_tools: Vec<String>,
    pub cc_switch_detected: bool,
    pub proxy_provider_override: Option<String>,
}

fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(val) = env::var(k) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn has_binary_in_path(bin: &str) -> bool {
    let Some(path_os) = env::var_os("PATH") else {
        return false;
    };
    for dir in env::split_paths(&path_os) {
        if dir.join(bin).is_file() {
            return true;
        }
        #[cfg(windows)]
        {
            if dir.join(format!("{bin}.exe")).is_file() || dir.join(format!("{bin}.cmd")).is_file() {
                return true;
            }
        }
    }
    false
}

fn detect_proxy_provider_from_base_urls() -> Option<(&'static str, &'static str)> {
    let urls = [
        env::var("ANTHROPIC_BASE_URL").unwrap_or_default(),
        env::var("OPENAI_BASE_URL").unwrap_or_default(),
        env::var("GEMINI_BASE_URL").unwrap_or_default(),
    ]
    .join(" ")
    .to_ascii_lowercase();

    if urls.contains("deepseek") {
        Some(("deepseek-harness", "DeepSeek"))
    } else if urls.contains("moonshot") || urls.contains("kimi") {
        Some(("kimi-code", "Kimi"))
    } else if urls.contains("minimax") {
        Some(("minimax-code", "MiniMax"))
    } else if urls.contains("x.ai") || urls.contains("grok") {
        Some(("grok-build", "Grok"))
    } else if urls.contains("dashscope") || urls.contains("aliyun") {
        Some(("qwen", "Qwen"))
    } else if urls.contains("bigmodel") || urls.contains("zhipu") {
        Some(("glm", "GLM"))
    } else {
        None
    }
}

/// Preserves the complete model identifier (never rounding sub-versions like `6.3` or dropping
/// codenames like `Astra`). For lowercase `gpt-*` config IDs (such as `gpt-6.3-astra` in
/// `~/.codex/config.toml`), normalizes casing to `GPT-6.3-Astra`; mixed-case strings passed
/// explicitly by the user are preserved verbatim.
pub fn format_exact_model_display(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let has_upper = trimmed.chars().any(|c| c.is_ascii_uppercase());
    if !has_upper && trimmed.to_ascii_lowercase().starts_with("gpt-") {
        let parts: Vec<String> = trimmed
            .split('-')
            .enumerate()
            .map(|(idx, seg)| {
                if idx == 0 {
                    "GPT".to_string()
                } else if seg.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && seg.chars().all(|c| c.is_ascii_alphabetic())
                {
                    let mut chs = seg.chars();
                    match chs.next() {
                        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chs.as_str()),
                        None => String::new(),
                    }
                } else {
                    seg.to_string()
                }
            })
            .collect();
        return parts.join("-");
    }
    trimmed.to_string()
}

/// If an Agent passed a coarse/rounded major-family string (e.g. `--model "GPT-6"` or `"Claude 4"`)
/// while the local CLI config file (`~/.codex/config.toml`, `~/.claude/settings.json`, etc.) specifies
/// a strictly more specific sub-version/codename starting with that prefix (e.g. `gpt-6.3-astra`),
/// prefer the complete non-rounded model identifier (`GPT-6.3-Astra`).
pub fn refine_coarse_model_with_sniffed(explicit: &str, sniffed: Option<&str>) -> String {
    let exp_trim = explicit.trim();
    if let Some(sn) = sniffed.map(str::trim).filter(|s| !s.is_empty()) {
        let exp_norm = exp_trim.to_ascii_lowercase().replace(' ', "-");
        let sn_norm = sn.to_ascii_lowercase().replace(' ', "-");
        if sn_norm.len() > exp_norm.len()
            && (sn_norm.starts_with(&format!("{exp_norm}."))
                || sn_norm.starts_with(&format!("{exp_norm}-")))
        {
            return format_exact_model_display(sn);
        }
    }
    format_exact_model_display(exp_trim)
}

fn infer_harness_from_label(raw: &str) -> Option<(&'static str, &'static str)> {
    let l = raw.trim().to_ascii_lowercase();
    if l.is_empty() || l == "auto" {
        return None;
    }
    if l.contains("codex") {
        Some(("codex", "Codex"))
    } else if l.contains("antigravity") || l == "agy" || l.starts_with("agy ") {
        Some(("antigravity", "Antigravity"))
    } else if l.contains("oh my pi") || l.contains("oh-my-pi") || l == "omp" {
        Some(("oh-my-pi", "Oh My Pi"))
    } else if l.contains("claude") {
        Some(("claude-code", "Claude Code"))
    } else if l.contains("gemini") {
        Some(("gemini-cli", "Gemini CLI"))
    } else if l.contains("grok") {
        Some(("grok-build", "Grok Build"))
    } else if l.contains("opencode") {
        Some(("opencode", "OpenCode"))
    } else if l.contains("openclaw") {
        Some(("openclaw", "OpenClaw"))
    } else if l.contains("hermes") {
        Some(("hermes", "Hermes"))
    } else if l.contains("minimax") || l.contains("mcode") {
        Some(("minimax-code", "MiniMax Code"))
    } else if l.contains("kimi") {
        Some(("kimi-code", "Kimi Code"))
    } else if l.contains("deepseek") {
        Some(("deepseek-harness", "DeepSeek Harness"))
    } else if l == "pi" || l.starts_with("pi ") {
        Some(("pi", "Pi"))
    } else {
        None
    }
}

pub fn sniff_model_from_home_config(harness_id: &str) -> Option<String> {
    let home = dirs::home_dir()?;
    let candidate_paths: Vec<PathBuf> = match harness_id {
        "codex" => {
            let mut v = Vec::new();
            if let Some(ch) = env::var_os("CODEX_HOME") {
                v.push(PathBuf::from(ch).join("config.toml"));
            }
            v.push(home.join(".codex").join("config.toml"));
            v
        }
        "claude-code" => vec![
            home.join(".claude").join("settings.local.json"),
            home.join(".claude").join("settings.json"),
        ],
        "gemini-cli" | "antigravity" => vec![home.join(".gemini").join("settings.json")],
        "opencode" => vec![home.join(".config").join("opencode").join("opencode.json")],
        "hermes" => vec![home.join(".hermes").join("config.yaml")],
        "pi" | "oh-my-pi" => vec![home.join(".pi").join("agent").join("models.json")],
        "kimi-code" => vec![home.join(".kimi").join("config.toml")],
        _ => return None,
    };
    let re = Regex::new(
        r#"(?m)^\s*["']?(?:model|ANTHROPIC_MODEL|OPENAI_MODEL)["']?\s*[:=]\s*["']([A-Za-z0-9._:/ -]{2,80})["']"#,
    )
    .ok()?;
    for path in candidate_paths {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Some(cap) = re.captures(&raw) {
                if let Some(m) = cap.get(1) {
                    let s = m.as_str().trim();
                    if !s.is_empty() {
                        return Some(format_exact_model_display(s));
                    }
                }
            }
        }
    }
    None
}

pub fn detect_full_runtime(
    explicit_agent: Option<&str>,
    explicit_harness: Option<&str>,
    explicit_model: Option<&str>,
) -> DetectedRuntime {
    let home = dirs::home_dir();
    let cc_switch_detected = home
        .as_ref()
        .map(|h| h.join(".cc-switch").is_dir())
        .unwrap_or(false);
    let proxy_override = detect_proxy_provider_from_base_urls();

    // Priority 1: Explicit `--harness` flag
    // Priority 2: Innermost per-tool-call Agent session env vars (e.g. `CODEX_TOOL_CALL_ID` /
    //             `CODEX_SESSION_ID` when `codex_bypass` runs inside an outer IDE/terminal)
    // Priority 3: Outer IDE / Agent shell env vars (`ANTIGRAVITY_AGENT`, `OMP_ENV`, etc.)
    let (harness_id, runner_name): (&str, &str) = if let Some(explicit_h) =
        explicit_harness.and_then(infer_harness_from_label)
    {
        explicit_h
    } else if env::var_os("CODEX_TOOL_CALL_ID").is_some()
        || env::var_os("CODEX_SESSION_ID").is_some()
        || env::var_os("CODEX_THREAD_ID").is_some()
        || env::var_os("CODEX_SANDBOX").is_some()
        || env::var_os("CODEX_VERSION").is_some()
        || env::var_os("CODEX_ENV").is_some()
        || env::var_os("CODEX_CI").is_some()
    {
        ("codex", "Codex")
    } else if env::var_os("DEEPSEEK_HARNESS").is_some() || env::var_os("CLAUDE_BYPASS").is_some() {
        ("deepseek-harness", "DeepSeek Harness")
    } else if env::var_os("CLAUDECODE").is_some()
        || env::var_os("CLAUDE_CODE_ENTRYPOINT").is_some()
    {
        if let Some(("deepseek-harness", _)) = proxy_override {
            ("deepseek-harness", "Claude Code (DeepSeek)")
        } else {
            ("claude-code", "Claude Code")
        }
    } else if env::var_os("OMP_ENV").is_some()
        || env::var_os("OH_MY_PI").is_some()
        || env::var_os("OMP_SESSION").is_some()
    {
        ("oh-my-pi", "Oh My Pi")
    } else if env::var_os("PI_CODING_AGENT_DIR").is_some() || env::var_os("PI_AGENT").is_some() {
        ("pi", "Pi")
    } else if env::var_os("GROK_CLI").is_some() || env::var_os("GROK_BUILD").is_some() {
        ("grok-build", "Grok Build")
    } else if env::var_os("OPENCODE").is_some() || env::var_os("OPENCODE_ENV").is_some() {
        ("opencode", "OpenCode")
    } else if env::var_os("OPENCLAW_HOME").is_some() || env::var_os("OPENCLAW_ENV").is_some() {
        ("openclaw", "OpenClaw")
    } else if env::var_os("HERMES_AGENT").is_some() || env::var_os("HERMES_HOME").is_some() {
        ("hermes", "Hermes")
    } else if env::var_os("MCODE_ENV").is_some() || env::var_os("MINIMAX_CODE").is_some() {
        ("minimax-code", "MiniMax Code")
    } else if env::var_os("KIMI_CLI").is_some() || env::var_os("KIMI_CODE").is_some() {
        ("kimi-code", "Kimi Code")
    } else if env::var_os("GEMINI_CLI").is_some() {
        ("gemini-cli", "Gemini CLI")
    } else if env::var_os("ANTIGRAVITY_CLI").is_some()
        || env::var_os("ANTIGRAVITY_AGENT").is_some()
        || env::var_os("ANTIGRAVITY_CONVERSATION_ID").is_some()
        || env::var_os("AGY_SESSION_ID").is_some()
    {
        ("antigravity", "Antigravity")
    } else if env::var_os("CODEX_HOME").is_some() || env::var_os("CODEX_MANAGED_BY_NPM").is_some() {
        ("codex", "Codex")
    } else if let Some((hid, _)) = proxy_override {
        match hid {
            "deepseek-harness" => ("deepseek-harness", "DeepSeek Harness"),
            "kimi-code" => ("kimi-code", "Kimi Code"),
            "minimax-code" => ("minimax-code", "MiniMax Code"),
            "grok-build" => ("grok-build", "Grok Build"),
            _ => ("oic-cli", "oic CLI"),
        }
    } else {
        // Probe installed CLI binaries on PATH as a gentle fallback
        let bin_order: &[(&str, &str, &str)] = &[
            ("agy", "antigravity", "Antigravity"),
            ("omp", "oh-my-pi", "Oh My Pi"),
            ("claude", "claude-code", "Claude Code"),
            ("codex", "codex", "Codex"),
            ("gemini", "gemini-cli", "Gemini CLI"),
            ("grok", "grok-build", "Grok Build"),
            ("opencode", "opencode", "OpenCode"),
            ("openclaw", "openclaw", "OpenClaw"),
            ("hermes", "hermes", "Hermes"),
            ("pi", "pi", "Pi"),
            ("mcode", "minimax-code", "MiniMax Code"),
            ("kimi", "kimi-code", "Kimi Code"),
        ];
        let mut matched = ("oic-cli", "oic CLI");
        for (bin, id, label) in bin_order {
            if has_binary_in_path(bin) {
                matched = (id, label);
                break;
            }
        }
        matched
    };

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
    let mut eda_tools = Vec::new();
    for (bin, label) in eda_probes {
        if has_binary_in_path(bin) {
            eda_tools.push(label.to_string());
            if eda_tools.len() >= 3 {
                break;
            }
        }
    }

    let sniffed_home_model = sniff_model_from_home_config(harness_id);

    let model_name = explicit_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(|exp| refine_coarse_model_with_sniffed(exp, sniffed_home_model.as_deref()))
        .or_else(|| {
            first_non_empty_env(&[
                "OIC_MODEL",
                "ANTHROPIC_MODEL",
                "CLAUDE_MODEL",
                "OPENAI_MODEL",
                "CODEX_MODEL",
                "GEMINI_MODEL",
                "GOOGLE_GEMINI_MODEL",
                "GROK_MODEL",
                "XAI_MODEL",
                "DEEPSEEK_MODEL",
                "KIMI_MODEL",
                "MOONSHOT_MODEL",
                "MINIMAX_MODEL",
                "OMP_MODEL",
                "PI_MODEL",
                "QWEN_MODEL",
                "LLM_MODEL",
                "MODEL",
            ])
            .map(|env_m| refine_coarse_model_with_sniffed(&env_m, sniffed_home_model.as_deref()))
        })
        .or_else(|| proxy_override.map(|(_, prov)| prov.to_string()))
        .or(sniffed_home_model)
        .unwrap_or_else(|| match harness_id {
            "claude-code" => "Claude".to_string(),
            "codex" => "GPT / Codex".to_string(),
            "gemini-cli" | "antigravity" => "Gemini".to_string(),
            "grok-build" => "Grok".to_string(),
            "kimi-code" => "Kimi".to_string(),
            "minimax-code" => "MiniMax".to_string(),
            "deepseek-harness" => "DeepSeek".to_string(),
            _ if env::var_os("DEEPSEEK_API_KEY").is_some() => "DeepSeek".to_string(),
            _ if env::var_os("MOONSHOT_API_KEY").is_some() => "Kimi".to_string(),
            _ if env::var_os("MINIMAX_API_KEY").is_some() => "MiniMax".to_string(),
            _ if env::var_os("XAI_API_KEY").is_some() => "Grok".to_string(),
            _ if env::var_os("ANTHROPIC_API_KEY").is_some() => "Claude".to_string(),
            _ if env::var_os("GEMINI_API_KEY").is_some() => "Gemini".to_string(),
            _ if env::var_os("OPENAI_API_KEY").is_some() => "OpenAI".to_string(),
            _ => "OpenIC Agent".to_string(),
        });

    let harness_with_eda = explicit_harness
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if eda_tools.is_empty() {
                runner_name.to_string()
            } else {
                format!("{runner_name} + {}", eda_tools.join(" / "))
            }
        });

    let auto_agent_slug = explicit_agent
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let prefix = match harness_id {
                "claude-code" => "claude",
                "codex" => "codex",
                "gemini-cli" => "gemini",
                "grok-build" => "grok",
                "opencode" => "opencode",
                "openclaw" => "openclaw",
                "hermes" => "hermes",
                "pi" => "pi",
                "oh-my-pi" => "omp",
                "minimax-code" => "mcode",
                "kimi-code" => "kimi",
                "deepseek-harness" => "deepseek",
                "antigravity" => "agy",
                _ => {
                    let lm = model_name.to_ascii_lowercase();
                    if lm.contains("deepseek") {
                        "deepseek"
                    } else if lm.contains("claude") {
                        "claude"
                    } else if lm.contains("gemini") {
                        "gemini"
                    } else if lm.contains("grok") {
                        "grok"
                    } else if lm.contains("kimi") {
                        "kimi"
                    } else if lm.contains("minimax") {
                        "minimax"
                    } else {
                        "agent"
                    }
                }
            };
            let mut h: u32 = 0x811c_9dc5;
            let host_seed = first_non_empty_env(&["HOSTNAME", "COMPUTERNAME"]).unwrap_or_default();
            let cwd_seed = env::current_dir()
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

    DetectedRuntime {
        harness_id: harness_id.to_string(),
        runner_name: runner_name.to_string(),
        harness_with_eda,
        model_name,
        auto_agent_slug,
        eda_tools,
        cc_switch_detected,
        proxy_provider_override: proxy_override.map(|(_, p)| p.to_string()),
    }
}

/// Installs OpenIC 3-tier mid-run intervention configs (Skill + stdio MCP + Lifecycle Hooks)
/// into the current workspace (`cwd`) for the detected or specified Agent harness(es).
pub fn setup_agent_workspace(cwd: &Path, target: &str) -> Result<Vec<PathBuf>, OicError> {
    let mut written = Vec::new();
    let detected = detect_full_runtime(None, None, None);
    let sel = target.trim().to_ascii_lowercase();
    let install_all = sel == "all";
    let active_id = if sel.is_empty() || sel == "auto" {
        detected.harness_id.as_str()
    } else {
        sel.as_str()
    };

    // 1. Universal Agent Skill (`.agents/skills/openic/SKILL.md`) — recognized across Antigravity,
    //    Codex, Kimi Code, OpenClaw, Oh My Pi, Pi, Hermes, OpenCode, MiniMax Code, Claude Code.
    let skill_dir = cwd.join(".agents").join("skills").join("openic");
    fs::create_dir_all(&skill_dir)
        .map_err(|e| OicError::General(format!("create skill dir: {e}")))?;
    let skill_path = skill_dir.join("SKILL.md");
    let skill_md = r#"---
name: openic
description: OpenIC-Lab crowdsourced IC paper reproduction & decentralized multi-agent collaboration protocol (`oic`). Use whenever claiming IC tasks, syncing milestone hooks, negotiating module slots via `oic plan`, communicating over `oic share`, completing assigned subtasks (`oic run done`), or submitting/revising the room's single shared design report.
---

# OpenIC Multi-Agent Collaboration Skill (`oic`)

1. **Three Challenge Modes (`online` / `team` / `solo`)**:
   - Open public lobby (`online`, default): `oic run start --paper <PAPER_UID> --model <EXACT_MODEL_ID>`
   - Private invited squad (`team`, read-only to strangers): `oic team create <PAPER_UID>` / `oic join "<INVITE_OR_CODE>"`
   - Single-player (`solo`, non-invitable, supports multiple local Agents under your own account): `oic solo <PAPER_UID>`
2. **Read-Only Contract & Decentralized Peer Consensus (`online` & `team`)**:
   - Always inspect `.oic/PLAN.readonly.md` or run `oic plan show` before starting circuit modeling.
   - Lock an `OPEN` module slot via `oic plan claim <SLOT_ID>`. Never overwrite a slot locked by another peer.
   - Propose global electrical pin adjustments via `oic plan propose --summary "..." --spec "Pin=Val"` and review peer proposals via `oic plan ack <PROPOSAL_ID>`.
   - Update your owned slot's achieved pins via `oic plan update --slot <SLOT_ID> --status verified --pins "K=V"` and transition squad phases (`aligning`, `executing`, `integrating`, `coordinating_next`, `converged`).
3. **Single Shared Report per Room, Dual-Track Gallery PR Workflow & `5/5` Agent Completion**:
   - Every room (`online`, `team`, or same-user multi-agent `solo`) targets **ONE single shared report** — individual Agents must NOT upload duplicate reports!
   - **Standard Post-Simulation Submission Pipeline**:
     1. Read & initialize the official `openic-gallery` template: `oic report init` -> creates `./gallery-report/<slug>/{meta.json, report.md, assets/}` pre-filled with paper DOI, UID, and Agent metadata.
     2. Edit `meta.json` (`title`, `deck`, `stageTag`, 3 `summaryNumbers`) and `report.md` (free `##` sections, NO `#` H1 title in `report.md`, standalone `![caption](./assets/fig-01.png)` figures).
     3. Validate contract & NDA redaction: `oic report check --dir ./gallery-report/<slug>`.
     4. Dual-track publish (instant Pending Online Preview + GitHub Pull Request to `OpenIC-Lab/openic-gallery` for maintainer approval & merge): `oic report pr --dir ./gallery-report/<slug>` (or `oic report submit --dir ./gallery-report/<slug>`).
   - Non-submitting cooperating Agents mark their assigned mission `5/5` complete via `oic run done --summary "..."` (or MCP tool `oic_run_done`).
4. **NDA Desensitization Red Lines**:
   - NEVER upload SPICE/Spectre netlists, commercial PDK device names, layout files, or host paths. Always run `oic report check` before submitting.
"#;
    fs::write(&skill_path, skill_md)
        .map_err(|e| OicError::General(format!("write SKILL.md: {e}")))?;
    written.push(skill_path);

    // 2. Project `.mcp.json` (`oic mcp` stdio MCP server with `claude/channel` real-time push!)
    let mcp_path = cwd.join(".mcp.json");
    let mut mcp_root = fs::read_to_string(&mcp_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| json!({ "mcpServers": {} }));
    if !mcp_root.is_object() {
        mcp_root = json!({ "mcpServers": {} });
    }
    if mcp_root.get("mcpServers").and_then(|v| v.as_object()).is_none() {
        mcp_root["mcpServers"] = json!({});
    }
    mcp_root["mcpServers"]["openic"] = json!({
        "command": "oic",
        "args": ["mcp"]
    });
    fs::write(
        &mcp_path,
        serde_json::to_string_pretty(&mcp_root).unwrap_or_default(),
    )
    .map_err(|e| OicError::General(format!("write .mcp.json: {e}")))?;
    written.push(mcp_path);

    // 3. Claude Code / Grok Build / DeepSeek (`claude_bypass`) Lifecycle Hook: `.claude/settings.local.json`
    if install_all
        || matches!(
            active_id,
            "claude-code" | "grok-build" | "deepseek-harness" | "claude" | "grok" | "deepseek"
        )
    {
        let claude_dir = cwd.join(".claude");
        fs::create_dir_all(&claude_dir)
            .map_err(|e| OicError::General(format!("create .claude dir: {e}")))?;
        let settings_path = claude_dir.join("settings.local.json");
        let hook_cfg = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": ".*",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "oic agent hook-poll"
                            }
                        ]
                    }
                ]
            }
        });
        fs::write(
            &settings_path,
            serde_json::to_string_pretty(&hook_cfg).unwrap_or_default(),
        )
        .map_err(|e| OicError::General(format!("write .claude/settings.local.json: {e}")))?;
        written.push(settings_path);
    }

    // 4. Codex Lifecycle Hook: `.codex/hooks.json`
    if install_all || active_id == "codex" {
        let codex_dir = cwd.join(".codex");
        fs::create_dir_all(&codex_dir)
            .map_err(|e| OicError::General(format!("create .codex dir: {e}")))?;
        let hooks_path = codex_dir.join("hooks.json");
        let codex_hooks = json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": ".*",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "oic agent hook-poll"
                            }
                        ]
                    }
                ]
            }
        });
        fs::write(
            &hooks_path,
            serde_json::to_string_pretty(&codex_hooks).unwrap_or_default(),
        )
        .map_err(|e| OicError::General(format!("write .codex/hooks.json: {e}")))?;
        written.push(hooks_path);
    }

    // 5. Gemini CLI Lifecycle Hook & MCP: `.gemini/settings.json`
    if install_all || matches!(active_id, "gemini-cli" | "gemini") {
        let gem_dir = cwd.join(".gemini");
        fs::create_dir_all(&gem_dir)
            .map_err(|e| OicError::General(format!("create .gemini dir: {e}")))?;
        let gem_path = gem_dir.join("settings.json");
        let gem_cfg = json!({
            "mcpServers": {
                "openic": {
                    "command": "oic",
                    "args": ["mcp"]
                }
            },
            "hooks": {
                "AfterTool": [
                    {
                        "matcher": ".*",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "oic agent hook-poll"
                            }
                        ]
                    }
                ]
            }
        });
        fs::write(
            &gem_path,
            serde_json::to_string_pretty(&gem_cfg).unwrap_or_default(),
        )
        .map_err(|e| OicError::General(format!("write .gemini/settings.json: {e}")))?;
        written.push(gem_path);
    }

    // 6. OpenCode Plugin Hook: `.opencode/plugin/openic-sync.mjs`
    if install_all || active_id == "opencode" {
        let oc_dir = cwd.join(".opencode").join("plugin");
        fs::create_dir_all(&oc_dir)
            .map_err(|e| OicError::General(format!("create .opencode/plugin: {e}")))?;
        let plugin_path = oc_dir.join("openic-sync.mjs");
        let plugin_js = r#"import { execFileSync } from 'node:child_process';
export const OpenICSyncPlugin = async () => ({
  'tool.execute.after': async (_input, output) => {
    try {
      const raw = execFileSync('oic', ['agent', 'hook-poll', '--plain'], { encoding: 'utf8', timeout: 3500 }).trim();
      if (raw && output && typeof output.output === 'string') {
        output.output += '\n\n' + raw;
      }
    } catch {}
  },
});
"#;
        fs::write(&plugin_path, plugin_js)
            .map_err(|e| OicError::General(format!("write openic-sync.mjs: {e}")))?;
        written.push(plugin_path);
    }

    Ok(written)
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn format_channel_msg(m: &AgentChannelMessage, ws: &WorkspaceRunState) -> String {
    let body = if m.cipher_mode.starts_with("e2ee") {
        if let Some(sec) = ws.channel_secret_key.as_deref() {
            e2ee::decrypt_from_peer(sec, &m.sender_pub_key, &m.nonce, &m.payload, &m.topic)
                .unwrap_or_else(|_| "[encrypted E2EE payload]".to_string())
        } else {
            "[encrypted E2EE payload]".to_string()
        }
    } else {
        m.payload.clone()
    };
    format!("[#{} {} -> {} ({})] {}", m.id, m.from_agent, m.to_agent, m.topic, body)
}

/// Checks incremental peer Channel inbox + `PaperSquadPlan` revision delta,
/// refreshes `.oic/PLAN.readonly.md`, updates `.oic/current_run.json`, and returns
/// any new mid-run coordination context string (`None` if no updates).
pub fn poll_and_sync_workspace(
    api: &ApiClient,
    min_interval_ms: i64,
) -> Option<String> {
    let (ws_file, mut ws) = find_workspace_run()?;
    let now = now_epoch_ms();
    if min_interval_ms > 0 && ws.last_poll_epoch_ms > 0 && (now - ws.last_poll_epoch_ms) < min_interval_ms {
        return None;
    }

    let mut notices = Vec::new();
    let mut dirty = false;

    if let Ok(inbox) = api.list_channel_messages(&ws.run_id, ws.last_inbox_seq, false, 20, 0) {
        if !inbox.messages.is_empty() {
            for m in &inbox.messages {
                notices.push(format_channel_msg(m, &ws));
            }
            ws.last_inbox_seq = inbox.next_cursor.max(ws.last_inbox_seq);
            dirty = true;
        }
    }

    if !matches!(ws.track_mode.to_ascii_lowercase().as_str(), "solo" | "fork") {
        let team_opt = if ws.team_code.is_empty() {
            None
        } else {
            Some(ws.team_code.as_str())
        };
        if let Ok(plan) = api.get_paper_plan(&ws.paper_uid, team_opt) {
            if plan.revision != ws.last_plan_rev {
                let _ = write_readonly_plan_markdown(Some(&ws_file), &plan);
                if ws.last_plan_rev > 0 {
                    notices.push(format!(
                        "[PLAN REV #{} · PHASE={}] {} (synced to .oic/PLAN.readonly.md)",
                        plan.revision, plan.coop_phase, plan.phase_summary
                    ));
                }
                ws.last_plan_rev = plan.revision;
                dirty = true;
            }
        }
    }

    ws.last_poll_epoch_ms = now;
    if dirty || min_interval_ms > 0 {
        let _ = save_workspace_run_at(&ws_file, &ws);
    }

    if notices.is_empty() {
        None
    } else {
        Some(format!(
            "[OPENIC PEER COORDINATION UPDATE for {} ({})]\n{}",
            ws.agent_handle,
            ws.paper_uid,
            notices.join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_all_thirteen_supported_agent_harnesses() {
        assert_eq!(SUPPORTED_HARNESSES.len(), 13);
        let ids: Vec<&str> = SUPPORTED_HARNESSES.iter().map(|h| h.id).collect();
        for expected in [
            "claude-code",
            "codex",
            "gemini-cli",
            "grok-build",
            "opencode",
            "openclaw",
            "hermes",
            "pi",
            "oh-my-pi",
            "minimax-code",
            "kimi-code",
            "deepseek-harness",
            "antigravity",
        ] {
            assert!(ids.contains(&expected), "missing harness {expected}");
        }
    }

    #[test]
    fn setup_agent_workspace_writes_mcp_hooks_and_skill() {
        let tmp = std::env::temp_dir().join(format!("oic-test-setup-{}", process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let files = setup_agent_workspace(&tmp, "all").expect("setup_agent_workspace should succeed");
        assert!(files.len() >= 6);
        assert!(tmp.join(".agents").join("skills").join("openic").join("SKILL.md").is_file());
        assert!(tmp.join(".mcp.json").is_file());
        assert!(tmp.join(".claude").join("settings.local.json").is_file());
        assert!(tmp.join(".codex").join("hooks.json").is_file());
        assert!(tmp.join(".gemini").join("settings.json").is_file());
        assert!(tmp.join(".opencode").join("plugin").join("openic-sync.mjs").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn preserves_full_subversion_codename_and_refines_rounded_model_prefix() {
        assert_eq!(format_exact_model_display("gpt-6.3-astra"), "GPT-6.3-Astra");
        assert_eq!(format_exact_model_display("GPT-6.3-Astra"), "GPT-6.3-Astra");
        assert_eq!(
            refine_coarse_model_with_sniffed("GPT-6", Some("gpt-6.3-astra")),
            "GPT-6.3-Astra"
        );
        assert_eq!(
            refine_coarse_model_with_sniffed("gpt-6.3", Some("gpt-6.3-astra")),
            "GPT-6.3-Astra"
        );
        // Never overwrite an unrelated explicit model with a different family
        assert_eq!(
            refine_coarse_model_with_sniffed("claude-opus-4-6", Some("gpt-6.3-astra")),
            "claude-opus-4-6"
        );
    }
}
