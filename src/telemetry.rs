use std::fs;
use std::sync::OnceLock;
use std::thread;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use ring::digest::{digest, SHA256};

use crate::harness;

#[derive(Debug, Clone)]
pub struct OicTelemetryContext {
    pub enabled: bool,
    pub cli_version: &'static str,
    pub os_family: &'static str,
    pub cpu_arch: &'static str,
    pub cpu_cores: usize,
    pub device_fp: String,
    pub agent_harness: String,
    pub agent_model: String,
    pub eda_csv: String,
    pub timezone: String,
}

static TELEMETRY_CTX: OnceLock<OicTelemetryContext> = OnceLock::new();

pub fn context() -> &'static OicTelemetryContext {
    TELEMETRY_CTX.get_or_init(detect_context)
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

fn detect_os_family() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        "freebsd" => "FreeBSD",
        other => other,
    }
}

fn detect_timezone() -> String {
    if let Some(tz) = first_non_empty_env(&["OIC_TZ", "TZ"]) {
        if !tz.starts_with(':') && tz.len() <= 48 {
            return tz;
        }
    }
    #[cfg(unix)]
    {
        if let Ok(target) = fs::read_link("/etc/localtime") {
            let lossy = target.to_string_lossy();
            if let Some(idx) = lossy.find("zoneinfo/") {
                let tz = &lossy[idx + "zoneinfo/".len()..];
                if !tz.is_empty() && tz.len() <= 48 {
                    return tz.to_string();
                }
            }
        }
    }
    String::new()
}

fn compute_privacy_safe_device_fp(os_family: &str, arch: &str, cores: usize) -> String {
    let home_seed = dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let host_seed =
        first_non_empty_env(&["HOSTNAME", "COMPUTERNAME", "USER", "USERNAME"]).unwrap_or_default();
    let raw = format!("openic-oic-fp-v2:{os_family}|{arch}|{cores}|{home_seed}|{host_seed}");
    let sum = digest(&SHA256, raw.as_bytes());
    let mut out = String::with_capacity(12);
    for b in &sum.as_ref()[..6] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02X}");
    }
    out
}

fn detect_eda_tools_lowercase() -> Vec<&'static str> {
    let probes = [
        "spectre",
        "ngspice",
        "xyce",
        "xschem",
        "klayout",
        "magic",
        "netgen",
        "openroad",
        "yosys",
        "verilator",
        "iverilog",
    ];
    let mut found = Vec::new();
    for bin in probes {
        if harness::has_binary_in_path(bin) {
            found.push(bin);
        }
    }
    found
}

fn is_telemetry_enabled() -> bool {
    if let Ok(v) = std::env::var("OIC_TELEMETRY") {
        let lower = v.trim().to_ascii_lowercase();
        if lower == "0" || lower == "false" || lower == "off" || lower == "no" {
            return false;
        }
    }
    if let Ok(dnt) = std::env::var("DO_NOT_TRACK") {
        if dnt.trim() == "1" {
            return false;
        }
    }
    true
}

fn detect_context() -> OicTelemetryContext {
    let enabled = is_telemetry_enabled();
    let os_family = detect_os_family();
    let cpu_arch = std::env::consts::ARCH;
    let cpu_cores = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let device_fp = compute_privacy_safe_device_fp(os_family, cpu_arch, cpu_cores);

    // Leverage the 13-Agent Harness Matrix & base-model penetrating probe from `harness.rs`
    let explicit_h = first_non_empty_env(&["OIC_HARNESS"]);
    let explicit_m = first_non_empty_env(&["OIC_MODEL"]);
    let rt = harness::detect_full_runtime(None, explicit_h.as_deref(), explicit_m.as_deref());

    let eda_csv = detect_eda_tools_lowercase().join(",");
    let timezone = detect_timezone();

    OicTelemetryContext {
        enabled,
        cli_version: env!("CARGO_PKG_VERSION"),
        os_family,
        cpu_arch,
        cpu_cores,
        device_fp,
        agent_harness: rt.runner_name,
        agent_model: rt.model_name,
        eda_csv,
        timezone,
    }
}

fn sanitize_ascii_header(val: &str, max_len: usize) -> Option<HeaderValue> {
    let cleaned: String = val
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && *c >= ' ' && *c <= '~')
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    HeaderValue::from_str(&cleaned).ok()
}

pub fn build_default_headers() -> HeaderMap {
    let mut map = HeaderMap::new();
    let ctx = context();
    if !ctx.enabled {
        return map;
    }
    let pairs: &[(&str, String, usize)] = &[
        ("x-oic-client", ctx.cli_version.to_string(), 24),
        ("x-oic-os", ctx.os_family.to_string(), 24),
        ("x-oic-arch", ctx.cpu_arch.to_string(), 20),
        ("x-oic-cores", ctx.cpu_cores.to_string(), 8),
        ("x-oic-device-fp", ctx.device_fp.clone(), 16),
        ("x-oic-harness", ctx.agent_harness.clone(), 40),
        ("x-oic-model", ctx.agent_model.clone(), 48),
        ("x-oic-eda", ctx.eda_csv.clone(), 96),
        ("x-oic-tz", ctx.timezone.clone(), 48),
    ];
    for (name_str, val, max_len) in pairs {
        if let (Ok(name), Some(hv)) = (
            HeaderName::from_bytes(name_str.as_bytes()),
            sanitize_ascii_header(val, *max_len),
        ) {
            map.insert(name, hv);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_fingerprint_is_12_uppercase_hex() {
        let fp = compute_privacy_safe_device_fp("macOS", "aarch64", 12);
        assert_eq!(fp.len(), 12);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    }

    #[test]
    fn default_headers_populate_core_metadata() {
        let ctx = context();
        assert!(!ctx.os_family.is_empty());
        assert!(!ctx.cpu_arch.is_empty());
        assert_eq!(ctx.device_fp.len(), 12);
    }
}
