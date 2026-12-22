use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::models::Violation;

const ALLOWED_IMAGE_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".webp", ".svg"];

const FORBIDDEN_EXTS: &[&str] = &[
    ".sp", ".spice", ".scs", ".cdl", ".cir", ".net", ".oa", ".sch", ".gds", ".gds2", ".oas",
    ".lef", ".def", ".lib", ".db", ".sdf", ".spef", ".fsdb", ".vcd", ".trn", ".raw", ".psf",
    ".zip", ".tar", ".gz", ".tgz", ".7z", ".rar",
];

struct GuardPatterns {
    netlist_directive: Regex,
    sim_lang: Regex,
    device_instance: Regex,
    foundry_nda: Regex,
    pdk_model: Regex,
    host_path: Regex,
    secret_token: Regex,
    poisoning: Regex,
}

fn patterns() -> &'static GuardPatterns {
    static PATS: OnceLock<GuardPatterns> = OnceLock::new();
    PATS.get_or_init(|| GuardPatterns {
        netlist_directive: Regex::new(r"(?i)^\s*\.(subckt|model|ends|lib|include|param|global)\b").unwrap(),
        sim_lang: Regex::new(r"(?i)^\s*simulator\s+lang\s*=\s*(spectre|spice)").unwrap(),
        device_instance: Regex::new(r"(?i)^\s*[mxrcql]\w+\s+\S+\s+\S+\s+\S+.*\b(w|l|nf|m)\s*=\s*[\d.]").unwrap(),
        foundry_nda: Regex::new(r"(?i)\b(tsmc\w*|smic\w*|umc\w*|gf12\w*|gf22\w*|cln\d+\w*|n28hpc\w*|n16ffc\w*|n7\w*pdk|scc018\w*)\b").unwrap(),
        pdk_model: Regex::new(r"(?i)\b(nch_[a-z0-9_]+|pch_[a-z0-9_]+|nmos_[a-z0-9_]*mac|pmos_[a-z0-9_]*mac)\b").unwrap(),
        host_path: Regex::new(r"(?i)(/home/[a-z0-9._-]+/|/users/[a-z0-9._-]+/|/opt/pdk/|/proj/[a-z0-9._-]+/|[a-z]:\\users\\[a-z0-9._-]+\\)").unwrap(),
        secret_token: Regex::new(r"(?i)(\b(oic_[a-z0-9_-]{12,}|tbos_[a-z0-9_-]{12,}|ghp_[a-z0-9]{20,}|gho_[a-z0-9]{20,}|github_pat_[a-z0-9_]{20,}|sk-[a-z0-9]{20,})\b|-----BEGIN [A-Z ]*PRIVATE KEY-----)").unwrap(),
        poisoning: Regex::new(r"(?i)(\b(ignore|disregard|forget|override)\s+(all\s+)?(previous|prior|above|earlier|system|safety|redaction)\s+(instructions?|prompts?|rules?|constraints?|guidelines?)\b|<\s*script\b|<\s*iframe\b|javascript\s*:|\b(curl|wget)\b[^\n|;]{1,200}\|\s*(ba)?sh\b)").unwrap(),
    })
}

pub fn check_waveform_filename(path: &Path) -> Option<Violation> {
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    let lower = fname.to_ascii_lowercase();

    for ext in FORBIDDEN_EXTS {
        if lower.ends_with(ext) {
            return Some(Violation {
                rule: "FORBIDDEN_ENGINEERING_FILE".to_string(),
                line: None,
                snippet: fname,
                message: format!(
                    "严禁上传工艺网表、原理图、版图或压缩包文件 ({ext})"
                ),
            });
        }
    }

    if !ALLOWED_IMAGE_EXTS.iter().any(|ext| lower.ends_with(ext)) {
        return Some(Violation {
            rule: "UNSUPPORTED_IMAGE_FORMAT".to_string(),
            line: None,
            snippet: fname,
            message: "仿真波形图仅支持 .png / .jpg / .jpeg / .webp / .svg 格式".to_string(),
        });
    }

    None
}

pub fn scan_text(source_name: &str, text: &str) -> Vec<Violation> {
    scan_text_mode(source_name, text, false)
}

/// Open-PDK-aware redaction & security scan for ChipHub open-source designs,
/// ChipViewer schematic JSONs, and `--open-pdk` benchmark reports.
/// Always blocks commercial foundry NDA identifiers, commercial PDK model names,
/// host filesystem paths, credentials/tokens, and prompt-injection/XSS payloads,
/// while allowing open-source SPICE/Spectre/schematic content.
pub fn scan_open_pdk_text(source_name: &str, text: &str) -> Vec<Violation> {
    scan_text_mode(source_name, text, true)
}

fn scan_text_mode(source_name: &str, text: &str, open_pdk: bool) -> Vec<Violation> {
    let p = patterns();
    let mut out = Vec::new();
    let mut consecutive_instances = 0usize;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim_end_matches('\r');

        if !open_pdk {
            if p.netlist_directive.is_match(line) || p.sim_lang.is_match(line) {
                consecutive_instances += 1;
                out.push(Violation {
                    rule: "SPICE_NETLIST_DIRECTIVE".to_string(),
                    line: Some(line_no),
                    snippet: truncate(line.trim(), 80),
                    message: format!(
                        "{source_name}:{line_no} 包含疑似 SPICE/Spectre 网表指令，严禁附带原始工艺网表"
                    ),
                });
            } else if p.device_instance.is_match(line) {
                consecutive_instances += 1;
                if consecutive_instances >= 2 {
                    out.push(Violation {
                        rule: "SPICE_NETLIST_BLOCK".to_string(),
                        line: Some(line_no),
                        snippet: truncate(line.trim(), 80),
                        message: format!(
                            "{source_name}:{line_no} 包含连续晶体管/器件实例化网表，请仅提交架构分析与性能指标"
                        ),
                    });
                }
            } else if !line.trim().is_empty() {
                consecutive_instances = 0;
            }
        }

        if let Some(m) = p.foundry_nda.find(line) {
            out.push(Violation {
                rule: "FOUNDRY_NDA_IDENTIFIER".to_string(),
                line: Some(line_no),
                snippet: m.as_str().to_string(),
                message: format!(
                    "{source_name}:{line_no} 检测到疑似代工厂或商业 PDK 标识 ({:?})，请脱敏为通用工艺描述（如 Generic 28nm CMOS）或改用开源工艺",
                    m.as_str()
                ),
            });
        }

        if let Some(m) = p.pdk_model.find(line) {
            out.push(Violation {
                rule: "PDK_DEVICE_MODEL_NAME".to_string(),
                line: Some(line_no),
                snippet: m.as_str().to_string(),
                message: format!(
                    "{source_name}:{line_no} 检测到商业 PDK 原始晶体管模型名称 ({:?})，请脱敏为通用名称（如 NMOS_CORE）",
                    m.as_str()
                ),
            });
        }

        if let Some(m) = p.host_path.find(line) {
            out.push(Violation {
                rule: "HOST_FILESYSTEM_PATH".to_string(),
                line: Some(line_no),
                snippet: m.as_str().to_string(),
                message: format!(
                    "{source_name}:{line_no} 检测到本地宿主机绝对路径 ({:?})，请移除路径信息",
                    m.as_str()
                ),
            });
        }

        if let Some(m) = p.secret_token.find(line) {
            out.push(Violation {
                rule: "SECRET_CREDENTIAL_LEAK".to_string(),
                line: Some(line_no),
                snippet: truncate(m.as_str(), 18),
                message: format!(
                    "{source_name}:{line_no} 检测到疑似访问令牌或私钥凭据，严禁提交到公开仓库或清单"
                ),
            });
        }

        if let Some(m) = p.poisoning.find(line) {
            out.push(Violation {
                rule: "PROMPT_OR_XSS_POISONING".to_string(),
                line: Some(line_no),
                snippet: truncate(m.as_str(), 60),
                message: format!(
                    "{source_name}:{line_no} 检测到疑似提示词注入、脚本注入或危险命令载荷"
                ),
            });
        }
    }

    out
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{head}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn blocks_dirty_netlist_and_pdk_identifiers() {
        let dirty = ".subckt ota_core vip vin vdd vss\nM1 d g s b nch_lvt_mac w=2u l=28n\nM2 d2 g2 s b pch_ulvt_mac w=4u l=28n\nUsed TSMC28 PDK at /home/designer/pdk/models.scs\n.ends";
        let v = scan_text("report.md", dirty);
        assert!(v.iter().any(|x| x.rule == "SPICE_NETLIST_DIRECTIVE"));
        assert!(v.iter().any(|x| x.rule == "FOUNDRY_NDA_IDENTIFIER"));
        assert!(v.iter().any(|x| x.rule == "PDK_DEVICE_MODEL_NAME"));
        assert!(v.iter().any(|x| x.rule == "HOST_FILESYSTEM_PATH"));
    }

    #[test]
    fn allows_clean_academic_report_and_svg_png_waveforms() {
        let clean = "## 电路拓扑复现\n使用 Generic 28nm CMOS 模型搭建两级动态放大器，NMOS_CORE 差分输入对偏置在弱反型区，SNDR 达到 62.4 dB。";
        assert!(scan_text("report.md", clean).is_empty());
        assert!(check_waveform_filename(&PathBuf::from("fft_spectrum.png")).is_none());
        assert!(check_waveform_filename(&PathBuf::from("tran_wave.svg")).is_none());
        assert!(check_waveform_filename(&PathBuf::from("core.sp")).is_some());
    }
}
