//! ChipHub V2 open-source design scaffolding, pure-Rust manifest validation
//! (parity with `openic-chiphub-template/tools/check.py --author`), Git commit
//! readiness inspection, and zero-GitHub-credential publishing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::find_workspace_run;
use crate::models::{OicError, Violation};
use crate::redact;
use crate::schematic::parse_netlist_subckts;

const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
const MAX_TASK_MD_BYTES: u64 = 32 * 1024;
const MAX_INSTANCE_REFS: usize = 8192;
const MAX_HIERARCHY_DEPTH: usize = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRepoContext {
    pub remote_url: String,
    pub owner: String,
    pub repo: String,
    pub commit_sha: String,
    pub subpath: String,
    pub tree_url: String,
    pub is_dirty: bool,
    pub head_pushed: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignInitResult {
    pub manifest_path: String,
    pub design_id: String,
    pub profile: String,
    pub kind: String,
    pub entry_name: String,
    pub view_count: usize,
    pub module_count: usize,
    pub challenge_files: Vec<String>,
    pub solves_challenge: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesignCheckReport {
    pub manifest_path: String,
    pub root: String,
    pub passed: bool,
    pub design_id: String,
    pub name: String,
    pub profile: String,
    pub kind: String,
    pub license: String,
    pub view_count: usize,
    pub path_count: usize,
    pub module_count: usize,
    pub has_challenge: bool,
    pub git: Option<GitRepoContext>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

fn slugify_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '.' || lower == '_' {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.' || c == '_').to_string();
    let mut safe = if trimmed.is_empty() || !trimmed.chars().next().unwrap().is_ascii_alphabetic() {
        format!("design-{trimmed}")
    } else {
        trimmed
    };
    safe.truncate(72);
    safe.trim_end_matches('-').to_string()
}

fn is_valid_rel_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 512 || path.trim() != path {
        return false;
    }
    if path
        .chars()
        .any(|c| (c as u32) < 32 || matches!(c, '\\' | ':' | '?' | '#' | '%'))
    {
        return false;
    }
    path.split('/').all(|seg| {
        !seg.is_empty() && seg.trim() == seg && seg != "." && seg != ".." && !seg.ends_with('.')
    })
}

/// Verifies a repository-relative path exists with exact case match (even on case-insensitive APFS),
/// is a regular file (zero symlinks), and is not a Git LFS pointer.
fn check_local_file(root: &Path, rel: &str) -> Result<(), String> {
    if !is_valid_rel_path(rel) {
        return Err(format!("无效相对路径: {rel}"));
    }
    let mut cur = root.to_path_buf();
    for part in rel.split('/') {
        let entries = fs::read_dir(&cur).map_err(|_| format!("目录无法读取: {rel}"))?;
        let mut found = false;
        for ent in entries.flatten() {
            if ent.file_name().to_str() == Some(part) {
                found = true;
                break;
            }
        }
        if !found {
            return Err(format!("文件缺失或大小写不符: {rel}"));
        }
        cur = cur.join(part);
        let meta = fs::symlink_metadata(&cur).map_err(|_| format!("无法读取文件元数据: {rel}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("禁止符号链接: {rel}"));
        }
    }
    if !cur.is_file() {
        return Err(format!("需要常规文件: {rel}"));
    }
    let mut f = fs::File::open(&cur).map_err(|_| format!("无法打开文件: {rel}"))?;
    let mut head = [0u8; 96];
    let n = f.read(&mut head).unwrap_or(0);
    if head[..n].starts_with(b"version https://git-lfs.github.com/spec/v1") {
        return Err(format!("仅有 Git LFS 指针，需提交真实对象: {rel}"));
    }
    Ok(())
}

fn allowed_formats_for_role(role: &str) -> Option<&'static [&'static str]> {
    Some(match role {
        "rtl" => &["verilog", "systemverilog", "vhdl"],
        "model" => &["verilog", "systemverilog", "veriloga", "spice", "spectre", "python", "vhdl"],
        "schematic" => &["xschem", "kicad", "oa", "chipviewer-json"],
        "symbol" => &["xschem-symbol"],
        "netlist" => &["spice", "spectre", "cdl", "verilog"],
        "extracted" => &["spice", "spectre", "cdl", "dspf"],
        "layout" => &["gds", "oasis", "magic", "oa", "chipviewer-json"],
        "abstract" => &["lef"],
        "timing" => &["liberty", "liberty-json"],
        "constraint" => &["sdc"],
        "generator" => &["python", "tcl", "scala"],
        "bench" => &["spice", "spectre", "verilog", "systemverilog", "vhdl", "python", "xschem"],
        "waveform" => &["vcd", "fst", "raw", "csv", "tsv", "npy"],
        "figure" => &["png", "jpeg", "webp", "pdf"],
        "data" => &["csv", "tsv", "npy", "json", "touchstone"],
        "report" => &["markdown", "pdf", "text", "json"],
        "verification" => &["text", "json", "xml", "pdf", "lyrdb"],
        "technology" => &["lyp", "lyp-map", "json", "text"],
        "config" => &["yaml", "json", "toml", "tcl", "core", "sby"],
        _ => return None,
    })
}

fn format_extensions(fmt: &str) -> Option<&'static [&'static str]> {
    Some(match fmt {
        "gds" => &[".gds", ".gds2", ".gdsii", ".gds.gz", ".gds2.gz", ".gdsii.gz"],
        "oasis" => &[".oas", ".oasis", ".oas.gz", ".oasis.gz"],
        "magic" => &[".mag"],
        "xschem" => &[".sch"],
        "xschem-symbol" => &[".sym"],
        "chipviewer-json" => &[".json", ".json.gz"],
        "verilog" => &[".v", ".vh"],
        "systemverilog" => &[".sv", ".svh", ".v", ".vh"],
        "vhdl" => &[".vhd", ".vhdl"],
        "liberty" => &[".lib", ".lib.gz"],
        "lef" => &[".lef", ".lef.gz"],
        "liberty-json" => &[".lib.json", ".json"],
        "spice" => &[".sp", ".spi", ".cir", ".spice", ".spc", ".ckt"],
        "spectre" => &[".scs", ".sp", ".spi", ".cir"],
        "veriloga" => &[".va", ".vams"],
        "kicad" => &[".kicad_sch"],
        "dspf" => &[".dspf"],
        "python" => &[".py"],
        "jpeg" => &[".jpg", ".jpeg"],
        "png" => &[".png"],
        "webp" => &[".webp"],
        "pdf" => &[".pdf"],
        "csv" => &[".csv"],
        "vcd" => &[".vcd"],
        "sdc" => &[".sdc"],
        _ => return None,
    })
}

fn selector_for_format(fmt: &str) -> Option<&'static str> {
    Some(match fmt {
        "gds" | "oasis" | "chipviewer-json" | "liberty" => "cell",
        "lef" => "macro",
        "spice" | "spectre" | "cdl" => "subckt",
        "verilog" | "systemverilog" | "veriloga" => "module",
        "vhdl" => "entity",
        "oa" => "oa-cellview",
        "kicad" => "component",
        _ => return None,
    })
}

pub fn parse_github_remote(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    let owner_re = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9-]{0,38}$").unwrap();
    let repo_re = Regex::new(r"^[A-Za-z0-9_.-]{1,100}$").unwrap();
    if !owner_re.is_match(owner) || !repo_re.is_match(repo) || matches!(repo, "." | "..") {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(cwd).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn probe_git_repo(root: &Path) -> Option<GitRepoContext> {
    let remote_url = run_git(root, &["remote", "get-url", "origin"])?;
    let (owner, repo) = parse_github_remote(&remote_url)?;
    let commit_sha = run_git(root, &["rev-parse", "HEAD"])?;
    if commit_sha.len() != 40 || !commit_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let sha_lower = commit_sha.to_ascii_lowercase();
    let prefix = run_git(root, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    let subpath = prefix.trim_matches('/').to_string();
    let tree_url = if subpath.is_empty() {
        format!("https://github.com/{owner}/{repo}/tree/{sha_lower}")
    } else {
        format!("https://github.com/{owner}/{repo}/tree/{sha_lower}/{subpath}")
    };
    let is_dirty = run_git(root, &["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let head_pushed = run_git(root, &["branch", "-r", "--contains", &sha_lower])
        .map(|s| !s.trim().is_empty());

    Some(GitRepoContext {
        remote_url,
        owner,
        repo,
        commit_sha: sha_lower,
        subpath,
        tree_url,
        is_dirty,
        head_pushed,
    })
}

fn walk_project_files(root: &Path, cur: &Path, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for path in items {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.starts_with('.') && name != ".openic" {
            continue;
        }
        if meta.is_dir() {
            if matches!(
                name,
                "node_modules" | "target" | "dist" | "build" | "__pycache__" | ".git" | ".oic"
            ) {
                continue;
            }
            walk_project_files(root, &path, out, limit);
        } else if meta.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                if let Some(s) = rel.to_str() {
                    let norm = s.replace('\\', "/");
                    if is_valid_rel_path(&norm) {
                        out.push(norm);
                    }
                }
            }
        }
    }
}

fn detect_spdx_license(root: &Path) -> (String, Option<String>) {
    for cand in ["LICENSE", "LICENSE.md", "LICENSE.txt", "COPYING"] {
        let p = root.join(cand);
        if p.is_file() && !p.is_symlink() {
            let txt = fs::read_to_string(&p).unwrap_or_default().to_ascii_lowercase();
            let spdx = if txt.contains("apache license") && txt.contains("2.0") {
                "Apache-2.0"
            } else if txt.contains("mit license") || txt.contains("permission is hereby granted, free of charge") {
                "MIT"
            } else if txt.contains("cern open hardware") {
                "CERN-OHL-S-2.0"
            } else if txt.contains("bsd 3-clause") {
                "BSD-3-Clause"
            } else if txt.contains("gnu general public license") {
                "GPL-3.0-or-later"
            } else {
                "Apache-2.0"
            };
            return (spdx.to_string(), Some(cand.to_string()));
        }
    }
    ("Apache-2.0".to_string(), None)
}

fn extract_sch_json_cells(path: &Path) -> (Option<String>, Vec<String>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (None, Vec::new());
    };
    let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return (None, Vec::new());
    };
    let top = val
        .get("topCellName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cells = val
        .get("cells")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (top, cells)
}

pub struct DesignInitOptions {
    pub root: PathBuf,
    pub id: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub process: Option<String>,
    pub license: Option<String>,
    pub entry: Option<String>,
    pub mono: bool,
    pub with_challenge: bool,
    pub solves_challenge: Option<String>,
    pub force: bool,
}

pub fn init_design_workspace(opts: DesignInitOptions) -> Result<DesignInitResult, OicError> {
    let root = opts
        .root
        .canonicalize()
        .map_err(|e| OicError::General(format!("Invalid root {}: {e}", opts.root.display())))?;

    let mut files = Vec::new();
    walk_project_files(&root, &root, &mut files, 500);

    let dir_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("openic-design");
    let design_id = slugify_id(opts.id.as_deref().unwrap_or(dir_name));
    let display_name = opts
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| dir_name.to_string());

    let manifest_rel = if opts.mono {
        format!(".openic/designs/{design_id}/openic.design.json")
    } else {
        "openic.design.json".to_string()
    };
    let manifest_abs = root.join(&manifest_rel);
    if manifest_abs.exists() && !opts.force {
        return Err(OicError::General(format!(
            "{} already exists (pass --force to overwrite)",
            manifest_abs.display()
        )));
    }

    let mut readme = files
        .iter()
        .find(|f| f.eq_ignore_ascii_case("README.md"))
        .cloned()
        .unwrap_or_else(|| "README.md".to_string());
    if !root.join(&readme).is_file() {
        fs::write(
            root.join(&readme),
            format!("# {display_name}\n\nOpen-source IC design packaged for OpenIC ChipHub.\n"),
        )
        .map_err(|e| OicError::General(format!("create {readme}: {e}")))?;
    } else {
        // Normalize exact case
        if let Some(exact) = files.iter().find(|f| f.eq_ignore_ascii_case("README.md")) {
            readme = exact.clone();
        }
    }

    let (detected_license, license_file) = detect_spdx_license(&root);
    let license = opts
        .license
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(detected_license);

    let mut views: Vec<Value> = Vec::new();
    let mut top_view_ids: Vec<String> = Vec::new();
    let mut detected_entry: Option<String> = None;
    let mut has_schematic = false;
    let mut has_netlist = false;
    let mut has_layout = false;
    let mut has_abstract = false;
    let mut has_rtl = false;
    let mut used_ids = BTreeSet::new();

    let mut next_vid = |prefix: &str, stem: &str| -> String {
        let base = slugify_id(&format!("{prefix}-{stem}"));
        let mut cand = base.clone();
        let mut n = 2usize;
        while !used_ids.insert(cand.clone()) {
            cand = format!("{base}-{n}");
            n += 1;
        }
        cand
    };

    for rel in &files {
        let lower = rel.to_ascii_lowercase();
        if lower == "openic.design.json" || lower.ends_with("/openic.design.json") {
            continue;
        }
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("view");

        if lower.ends_with(".sch.json")
            || lower.ends_with(".schematic.json")
            || lower.ends_with(".chipviewer.json")
        {
            has_schematic = true;
            let (top_c, cells) = extract_sch_json_cells(&root.join(rel));
            let primary = top_c.or_else(|| cells.first().cloned());
            if detected_entry.is_none() {
                detected_entry = primary.clone();
            }
            let vid = next_vid("sch", primary.as_deref().unwrap_or(stem));
            let mut v = json!({
                "id": vid,
                "role": "schematic",
                "format": "chipviewer-json",
                "files": [rel],
            });
            if let Some(cell_name) = primary {
                v["select"] = json!({ "type": "cell", "name": cell_name });
            }
            top_view_ids.push(vid);
            views.push(v);
        } else if lower.ends_with(".sch") {
            has_schematic = true;
            if detected_entry.is_none() {
                detected_entry = Some(stem.to_string());
            }
            let vid = next_vid("sch", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "schematic",
                "format": "xschem",
                "files": [rel],
            }));
        } else if lower.ends_with(".scs") {
            has_netlist = true;
            let subckts = fs::read_to_string(root.join(rel))
                .map(|t| parse_netlist_subckts(&t))
                .unwrap_or_default();
            if detected_entry.is_none() {
                detected_entry = subckts.last().cloned().or_else(|| Some(stem.to_string()));
            }
            let vid = next_vid("net", stem);
            let mut v = json!({
                "id": vid,
                "role": "netlist",
                "format": "spectre",
                "files": [rel],
            });
            if let Some(sub) = subckts.last() {
                v["select"] = json!({ "type": "subckt", "name": sub });
            }
            top_view_ids.push(vid);
            views.push(v);
        } else if lower.ends_with(".sp")
            || lower.ends_with(".spi")
            || lower.ends_with(".cir")
            || lower.ends_with(".spice")
        {
            has_netlist = true;
            let subckts = fs::read_to_string(root.join(rel))
                .map(|t| parse_netlist_subckts(&t))
                .unwrap_or_default();
            if detected_entry.is_none() {
                detected_entry = subckts.last().cloned().or_else(|| Some(stem.to_string()));
            }
            let vid = next_vid("net", stem);
            let mut v = json!({
                "id": vid,
                "role": "netlist",
                "format": "spice",
                "files": [rel],
            });
            if let Some(sub) = subckts.last() {
                v["select"] = json!({ "type": "subckt", "name": sub });
            }
            top_view_ids.push(vid);
            views.push(v);
        } else if lower.ends_with(".gds")
            || lower.ends_with(".gds2")
            || lower.ends_with(".gdsii")
            || lower.ends_with(".gds.gz")
        {
            has_layout = true;
            let top_guess = opts
                .entry
                .clone()
                .or_else(|| detected_entry.clone())
                .unwrap_or_else(|| stem.trim_end_matches(".gds").to_string());
            let vid = next_vid("lay", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "layout",
                "format": "gds",
                "files": [rel],
                "select": { "type": "cell", "name": top_guess },
            }));
        } else if lower.ends_with(".oas") || lower.ends_with(".oasis") {
            has_layout = true;
            let top_guess = opts
                .entry
                .clone()
                .or_else(|| detected_entry.clone())
                .unwrap_or_else(|| stem.to_string());
            let vid = next_vid("lay", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "layout",
                "format": "oasis",
                "files": [rel],
                "select": { "type": "cell", "name": top_guess },
            }));
        } else if lower.ends_with(".mag") {
            has_layout = true;
            let vid = next_vid("lay", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "layout",
                "format": "magic",
                "files": [rel],
            }));
        } else if lower.ends_with(".lef") || lower.ends_with(".lef.gz") {
            has_abstract = true;
            let vid = next_vid("abs", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "abstract",
                "format": "lef",
                "files": [rel],
            }));
        } else if lower.ends_with(".sv") || lower.ends_with(".v") {
            has_rtl = true;
            let fmt = if lower.ends_with(".sv") {
                "systemverilog"
            } else {
                "verilog"
            };
            if detected_entry.is_none() {
                detected_entry = Some(stem.to_string());
            }
            let vid = next_vid("rtl", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "rtl",
                "format": fmt,
                "files": [rel],
                "select": { "type": "module", "name": stem },
            }));
        } else if lower.ends_with(".raw") {
            let vid = next_vid("wave", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "waveform",
                "format": "raw",
                "files": [rel],
            }));
        } else if lower.ends_with("report.md") {
            let vid = next_vid("rep", stem);
            top_view_ids.push(vid.clone());
            views.push(json!({
                "id": vid,
                "role": "report",
                "format": "markdown",
                "files": [rel],
            }));
        }
    }

    let profile = if has_schematic || has_netlist {
        "circuit"
    } else if has_layout && has_abstract {
        "macro"
    } else if has_layout {
        "layout"
    } else if has_rtl {
        "rtl"
    } else {
        "circuit"
    }
    .to_string();

    let kind = opts
        .kind
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if (has_schematic || has_netlist) && has_rtl {
                "mixed"
            } else if has_rtl && !has_schematic && !has_netlist {
                "digital"
            } else {
                "analog"
            }
            .to_string()
        });

    let entry_name = opts
        .entry
        .filter(|s| !s.trim().is_empty())
        .or(detected_entry)
        .unwrap_or_else(|| design_id.replace('-', "_"));

    let solves = opts.solves_challenge.or_else(|| {
        find_workspace_run()
            .map(|(_, ws)| ws.paper_uid)
            .filter(|s| !s.trim().is_empty())
    });

    let top_mod_id = slugify_id(&entry_name);
    let mut doc = json!({
        "version": 2,
        "profile": profile,
        "id": design_id,
        "name": display_name,
        "kind": kind,
        "process": opts.process.unwrap_or_else(|| "OpenPDK / open-source process".to_string()),
        "description": format!("{display_name} open-source IC design."),
        "license": license,
        "readme": readme,
        "entry": { "name": entry_name },
        "views": views,
        "hierarchy": {
            "top": top_mod_id,
            "complete": false,
            "modules": [
                {
                    "id": top_mod_id,
                    "name": entry_name,
                    "views": top_view_ids,
                }
            ]
        }
    });
    if let Some(lf) = license_file {
        doc["licenseFile"] = json!(lf);
    }
    if let Some(ref sc) = solves {
        doc["solvesChallenge"] = json!(sc);
    }

    let mut challenge_files = Vec::new();
    if opts.with_challenge {
        let ch_dir = root.join(".openic").join("challenge");
        fs::create_dir_all(&ch_dir)
            .map_err(|e| OicError::General(format!("create .openic/challenge: {e}")))?;
        let spec_rel = ".openic/challenge/spec.yaml";
        let task_rel = ".openic/challenge/TASK.md";
        if opts.force || !root.join(spec_rel).exists() {
            fs::write(
                root.join(spec_rel),
                format!(
                    "title: \"{display_name} Open Design Challenge\"\nfield: analog_mixed_signal\ntarget_dut: \"{entry_name}\"\nmetrics:\n  - id: primary_spec\n    label: \"Primary Metric\"\n    target: \"TBD (replace with verified result)\"\n"
                ),
            )
            .map_err(|e| OicError::General(format!("write {spec_rel}: {e}")))?;
        }
        if opts.force || !root.join(task_rel).exists() {
            fs::write(
                root.join(task_rel),
                format!(
                    "# {display_name} — Open Circuit Challenge\n\n## Objective\nReproduce or improve the verified metrics of `{entry_name}` under the documented load and corner conditions.\n\n## Verification Conditions\n- Replace with verified load, supply, and PVT testbench conditions.\n"
                ),
            )
            .map_err(|e| OicError::General(format!("write {task_rel}: {e}")))?;
        }
        doc["challenge"] = json!({
            "spec": spec_rel,
            "task": task_rel,
            "field": if kind == "digital" { "digital" } else if kind == "rf" { "rf" } else if kind == "photonics" { "silicon_photonics" } else { "analog_mixed_signal" },
            "title": format!("{display_name} Open Challenge"),
            "targetDut": format!("Reproduce or beat verified specs of {entry_name}."),
            "difficulty": "intermediate",
            "metrics": [
                { "id": "primary", "label": "Primary Metric", "target": "TBD", "unit": "" }
            ]
        });
        challenge_files.push(spec_rel.to_string());
        challenge_files.push(task_rel.to_string());
    }

    if let Some(parent) = manifest_abs.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| OicError::General(format!("create {}: {e}", parent.display())))?;
    }
    let pretty = serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n";
    fs::write(&manifest_abs, pretty)
        .map_err(|e| OicError::General(format!("write {}: {e}", manifest_abs.display())))?;

    let mut notes = Vec::new();
    if views.is_empty() {
        notes.push("No design source views were auto-detected. Add your verified schematic/netlist/layout/RTL files to `views` before running `oic design check`.".into());
    }
    notes.push("Review `process`, `license`, `description`, and `hierarchy`, then run `oic design check`.".into());

    Ok(DesignInitResult {
        manifest_path: manifest_rel,
        design_id,
        profile,
        kind,
        entry_name,
        view_count: views.len(),
        module_count: 1,
        challenge_files,
        solves_challenge: solves.unwrap_or_default(),
        notes,
    })
}

pub fn check_design_manifest(
    manifest_path: &Path,
    root: &Path,
    expected_login: Option<&str>,
) -> Result<(DesignCheckReport, Vec<Violation>), OicError> {
    if manifest_path.is_symlink() || !manifest_path.is_file() {
        return Err(OicError::General(format!(
            "Manifest must be a regular file: {}",
            manifest_path.display()
        )));
    }
    let meta = fs::metadata(manifest_path)
        .map_err(|e| OicError::General(format!("stat {}: {e}", manifest_path.display())))?;
    if meta.len() == 0 || meta.len() > MAX_MANIFEST_BYTES {
        return Err(OicError::General(
            "openic.design.json must be between 1 B and 512 KiB".into(),
        ));
    }
    let raw = fs::read_to_string(manifest_path)
        .map_err(|e| OicError::General(format!("read {}: {e}", manifest_path.display())))?;
    let mut violations = redact::scan_open_pdk_text("openic.design.json", &raw);

    let doc: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| OicError::General(format!("Invalid JSON in {}: {e}", manifest_path.display())))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| OicError::General("openic.design.json root must be a JSON object".into()))?;

    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if obj.get("version").and_then(Value::as_i64) != Some(2) {
        errors.push("version 必须为 2 (ChipHub V2 清单)".into());
    }
    let id_re = Regex::new(r"^[a-z][a-z0-9._-]{0,79}$").unwrap();
    let design_id = obj.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if !id_re.is_match(&design_id) {
        errors.push(format!("id 格式不合法 (需匹配 ^[a-z][a-z0-9._-]{{0,79}}$): {:?}", design_id));
    }
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if name.is_empty() || name.len() > 160 {
        errors.push("name 不能为空且不超过 160 字符".into());
    }
    let profile = obj.get("profile").and_then(Value::as_str).unwrap_or("").to_string();
    if !matches!(
        profile.as_str(),
        "circuit" | "rtl" | "layout" | "macro" | "library" | "model" | "generator"
    ) {
        errors.push(format!("profile 不受支持: {:?}", profile));
    }
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
    if !matches!(
        kind.as_str(),
        "analog" | "mixed" | "digital" | "rf" | "memory" | "photonics" | "stdcell"
    ) {
        errors.push(format!("kind 不受支持: {:?}", kind));
    }
    let license = obj.get("license").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if license.is_empty() || license.eq_ignore_ascii_case("NOASSERTION") {
        errors.push("公开发布到 ChipHub 必须声明明确的开源许可证（license 不能为 NOASSERTION）".into());
    }
    let process = obj.get("process").and_then(Value::as_str).unwrap_or("").trim();
    if process == "待替换为实际工艺" {
        errors.push("请将模板工艺占位符替换为实际开源工艺".into());
    }

    let mut paths_to_verify = BTreeSet::new();
    let readme = obj.get("readme").and_then(Value::as_str).unwrap_or("");
    if !is_valid_rel_path(readme) {
        errors.push("readme 必须为仓库内合法相对路径".into());
    } else {
        paths_to_verify.insert(readme.to_string());
    }
    if let Some(lf) = obj.get("licenseFile").and_then(Value::as_str) {
        if !is_valid_rel_path(lf) {
            errors.push("licenseFile 必须为合法相对路径".into());
        } else {
            paths_to_verify.insert(lf.to_string());
        }
    }

    let entry_name = obj
        .get("entry")
        .and_then(|e| e.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if entry_name.is_empty() || entry_name == "$cell" {
        errors.push("entry.name 需要具体入口名（不能为 $cell）".into());
    }
    let index_from = obj
        .get("entry")
        .and_then(|e| e.get("indexFrom"))
        .and_then(Value::as_str)
        .map(str::to_string);

    // Views validation
    let mut view_roles: BTreeMap<String, String> = BTreeMap::new();
    let mut has_layout_view = false;
    let views_arr = obj.get("views").and_then(Value::as_array);
    let view_count = views_arr.map(Vec::len).unwrap_or(0);
    if view_count == 0 || view_count > 256 {
        errors.push("views 须包含 1..256 个视图声明".into());
    }
    if let Some(varr) = views_arr {
        for (idx, v) in varr.iter().enumerate() {
            let Some(vobj) = v.as_object() else {
                errors.push(format!("views[{idx}] 必须为对象"));
                continue;
            };
            let vid = vobj.get("id").and_then(Value::as_str).unwrap_or("");
            if !id_re.is_match(vid) {
                errors.push(format!("views[{idx}].id 格式不合法: {:?}", vid));
                continue;
            }
            if view_roles.contains_key(vid) {
                errors.push(format!("view ID 重复: {vid}"));
                continue;
            }
            let role = vobj.get("role").and_then(Value::as_str).unwrap_or("");
            let fmt = vobj.get("format").and_then(Value::as_str).unwrap_or("");
            if let Some(allowed) = allowed_formats_for_role(role) {
                if !allowed.contains(&fmt) {
                    errors.push(format!("{vid}: role={role} 不支持 format={fmt}"));
                }
            } else {
                errors.push(format!("{vid}: 不支持的 role={role}"));
            }
            if role == "layout" {
                has_layout_view = true;
            }
            view_roles.insert(vid.to_string(), role.to_string());

            let files_arr = vobj.get("files").and_then(Value::as_array);
            if files_arr.map_or(true, |a| a.is_empty() || a.len() > 32) {
                errors.push(format!("{vid}: files 须包含 1..32 个相对路径"));
            } else if let Some(fa) = files_arr {
                for fpv in fa {
                    let fp = fpv.as_str().unwrap_or("");
                    if !is_valid_rel_path(fp) {
                        errors.push(format!("{vid}: 非法文件路径 {:?}", fp));
                        continue;
                    }
                    let fl = fp.to_ascii_lowercase();
                    if let Some(exts) = format_extensions(fmt) {
                        if !exts.iter().any(|e| fl.ends_with(e)) {
                            errors.push(format!("{vid}: 文件名与格式 {fmt} 不匹配 ({fp})"));
                        }
                    }
                    if matches!(
                        role,
                        "schematic" | "netlist" | "model" | "layout" | "rtl" | "timing" | "abstract"
                    ) && [".png", ".jpg", ".jpeg", ".webp", ".pdf", ".svg"]
                        .iter()
                        .any(|e| fl.ends_with(e))
                    {
                        errors.push(format!("{vid}: 静态图像不能充当源文件 ({fp})"));
                    }
                    paths_to_verify.insert(fp.to_string());
                }
            }
            if let Some(prev) = vobj.get("preview").and_then(Value::as_str) {
                let pl = prev.to_ascii_lowercase();
                if !is_valid_rel_path(prev)
                    || ![".png", ".jpg", ".jpeg", ".webp"].iter().any(|e| pl.ends_with(e))
                {
                    errors.push(format!("{vid}: preview 应为独立 PNG/JPEG/WebP 相对路径"));
                } else {
                    paths_to_verify.insert(prev.to_string());
                }
            }
            let sel = vobj.get("select").and_then(Value::as_object);
            if matches!(fmt, "gds" | "oasis" | "oa") || role == "rtl" {
                if sel.is_none() {
                    errors.push(format!("{vid}: 缺少入口选择器 select"));
                }
            }
            if let Some(sobj) = sel {
                let stype = sobj.get("type").and_then(Value::as_str).unwrap_or("");
                let sname = sobj.get("name").and_then(Value::as_str).unwrap_or("");
                if selector_for_format(fmt) != Some(stype) {
                    errors.push(format!("{vid}: select.type={stype} 与格式 {fmt} 不匹配"));
                }
                if sname.trim().is_empty() {
                    errors.push(format!("{vid}: select.name 不能为空"));
                }
                if sname == "$cell" && index_from.is_none() {
                    errors.push(format!("{vid}: 使用 $cell 需配置 entry.indexFrom"));
                }
            }
            if role == "timing" && vobj.get("corner").is_none() {
                errors.push(format!("{vid}: timing 视图需声明 corner PVT"));
            }
        }
    }

    if (matches!(profile.as_str(), "macro" | "layout") || has_layout_view) && process.is_empty() {
        errors.push("含版图的设计需说明 process（开源工艺或教学工艺）".into());
    }

    // Runs validation
    let mut run_ids = BTreeSet::new();
    if let Some(runs) = obj.get("runs").and_then(Value::as_array) {
        for r in runs {
            if let Some(rid) = r.get("id").and_then(Value::as_str) {
                if !run_ids.insert(rid.to_string()) {
                    errors.push(format!("run ID 重复: {rid}"));
                }
            }
        }
    }

    // Challenge validation
    let mut has_challenge = false;
    if let Some(ch) = obj.get("challenge").and_then(Value::as_object) {
        has_challenge = true;
        let spec = ch.get("spec").and_then(Value::as_str).unwrap_or("");
        let task = ch.get("task").and_then(Value::as_str).unwrap_or("");
        let field = ch.get("field").and_then(Value::as_str).unwrap_or("");
        let title = ch.get("title").and_then(Value::as_str).unwrap_or("").trim();
        let metrics = ch.get("metrics").and_then(Value::as_array);
        if !is_valid_rel_path(spec)
            || (!spec.to_ascii_lowercase().ends_with(".yaml")
                && !spec.to_ascii_lowercase().ends_with(".yml"))
        {
            errors.push("challenge.spec 应为合法的相对 .yaml/.yml 路径".into());
        } else {
            paths_to_verify.insert(spec.to_string());
        }
        if !is_valid_rel_path(task) || !task.to_ascii_lowercase().ends_with(".md") {
            errors.push("challenge.task 应为合法的相对 .md 路径".into());
        } else {
            paths_to_verify.insert(task.to_string());
            let task_abs = root.join(task);
            if task_abs.is_file() && !task_abs.is_symlink() {
                if let Ok(tmeta) = fs::metadata(&task_abs) {
                    if tmeta.len() > MAX_TASK_MD_BYTES {
                        errors.push("challenge.task Markdown 不能超过 32 KiB".into());
                    }
                }
                if let Ok(ttext) = fs::read_to_string(&task_abs) {
                    violations.extend(redact::scan_open_pdk_text(task, &ttext));
                }
            }
        }
        if !matches!(
            field,
            "analog_mixed_signal" | "digital" | "rf" | "silicon_photonics"
        ) {
            errors.push(format!("challenge.field 不合法: {:?}", field));
        }
        if title.len() < 3 {
            errors.push("challenge.title 至少 3 个字符".into());
        }
        if metrics.map_or(true, |m| m.is_empty() || m.len() > 16) {
            errors.push("challenge.metrics 需包含 1..16 项性能指标".into());
        }
    }

    // Hierarchy DAG validation
    let mut module_count = 0usize;
    let needs_hierarchy = matches!(profile.as_str(), "circuit" | "rtl" | "layout" | "macro");
    if let Some(hobj) = obj.get("hierarchy").and_then(Value::as_object) {
        if hobj.get("complete").and_then(Value::as_bool).is_none() {
            errors.push("新投稿必须显式声明 hierarchy.complete (true/false)".into());
        }
        let top = hobj.get("top").and_then(Value::as_str).unwrap_or("");
        let mods = hobj.get("modules").and_then(Value::as_array);
        if let Some(marr) = mods {
            module_count = marr.len();
            let mut mod_map: BTreeMap<String, &serde_json::Map<String, Value>> = BTreeMap::new();
            for m in marr {
                if let Some(mobj) = m.as_object() {
                    let mid = mobj.get("id").and_then(Value::as_str).unwrap_or("");
                    if !id_re.is_match(mid) {
                        errors.push(format!("模块 ID 不合法: {:?}", mid));
                        continue;
                    }
                    if mod_map.insert(mid.to_string(), mobj).is_some() {
                        errors.push(format!("模块 ID 重复: {mid}"));
                    }
                }
            }
            if !mod_map.contains_key(top) {
                errors.push(format!("hierarchy.top 未定义: {:?}", top));
            } else {
                let top_m = mod_map[top];
                let top_name = top_m.get("name").and_then(Value::as_str).unwrap_or("");
                if top_name != entry_name {
                    errors.push(format!(
                        "顶层模块 name ({top_name}) 应与 entry.name ({entry_name}) 一致"
                    ));
                }
                let top_roles: BTreeSet<&str> = top_m
                    .get("views")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter_map(|vid| view_roles.get(vid).map(String::as_str))
                    .collect();
                match profile.as_str() {
                    "circuit" if !top_roles.contains("schematic") && !top_roles.contains("netlist") => {
                        errors.push("circuit 顶层模块 views 至少需挂接 schematic 或 netlist".into());
                    }
                    "rtl" if !top_roles.contains("rtl") => {
                        errors.push("rtl 顶层模块 views 缺少 rtl 视图".into());
                    }
                    "layout" if !top_roles.contains("layout") => {
                        errors.push("layout 顶层模块 views 缺少 layout 视图".into());
                    }
                    "macro" if !top_roles.contains("layout") || !top_roles.contains("abstract") => {
                        errors.push("macro 顶层模块 views 需同时挂接 layout 与 abstract".into());
                    }
                    _ => {}
                }

                // Check instances, views, pairs, cycles, reachability & max depth
                let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
                let mut total_insts = 0usize;
                for (mid, mobj) in &mod_map {
                    let attached: BTreeSet<&str> = mobj
                        .get("views")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect();
                    for vid in &attached {
                        if !view_roles.contains_key(*vid) {
                            errors.push(format!("{mid} 引用了未声明的视图 {vid}"));
                        }
                    }
                    if let Some(pairs) = mobj.get("pairs").and_then(Value::as_array) {
                        for p in pairs {
                            let s = p.get("schematic").and_then(Value::as_str).unwrap_or("");
                            let l = p.get("layout").and_then(Value::as_str).unwrap_or("");
                            if !attached.contains(s)
                                || !attached.contains(l)
                                || view_roles.get(s).map(String::as_str) != Some("schematic")
                                || view_roles.get(l).map(String::as_str) != Some("layout")
                            {
                                errors.push(format!("{mid} 的 pairs 配对引用无效 ({s} / {l})"));
                            }
                        }
                    }
                    let mut inst_names = BTreeSet::new();
                    let mut children = Vec::new();
                    if let Some(insts) = mobj.get("instances").and_then(Value::as_array) {
                        total_insts += insts.len();
                        for inst in insts {
                            let iname = inst.get("name").and_then(Value::as_str).unwrap_or("");
                            let target = inst.get("module").and_then(Value::as_str).unwrap_or("");
                            if iname.is_empty() || !inst_names.insert(iname.to_string()) {
                                errors.push(format!("{mid} 内实例名无效或重复: {:?}", iname));
                            }
                            if !mod_map.contains_key(target) {
                                errors.push(format!("{mid}/{iname} 引用了未定义模块: {:?}", target));
                            } else {
                                children.push(target.to_string());
                            }
                        }
                    }
                    adj.insert(mid.clone(), children);
                }
                if total_insts > MAX_INSTANCE_REFS {
                    errors.push(format!("实例引用总数不能超过 {MAX_INSTANCE_REFS}"));
                }

                // DFS cycle + depth + reachability from top
                fn dfs_depth(
                    node: &str,
                    adj: &BTreeMap<String, Vec<String>>,
                    visiting: &mut BTreeSet<String>,
                    memo: &mut BTreeMap<String, usize>,
                    errors: &mut Vec<String>,
                ) -> usize {
                    if let Some(&d) = memo.get(node) {
                        return d;
                    }
                    if !visiting.insert(node.to_string()) {
                        errors.push(format!("检测到模块循环引用: {node}"));
                        return 1;
                    }
                    let mut max_child = 0usize;
                    if let Some(children) = adj.get(node) {
                        for ch in children {
                            let cd = dfs_depth(ch, adj, visiting, memo, errors);
                            if cd > max_child {
                                max_child = cd;
                            }
                        }
                    }
                    visiting.remove(node);
                    let depth = 1 + max_child;
                    memo.insert(node.to_string(), depth);
                    depth
                }
                let mut visiting = BTreeSet::new();
                let mut memo = BTreeMap::new();
                let top_depth = dfs_depth(top, &adj, &mut visiting, &mut memo, &mut errors);
                if top_depth > MAX_HIERARCHY_DEPTH {
                    errors.push(format!("模块层次深度 {top_depth} 超过上限 {MAX_HIERARCHY_DEPTH}"));
                }
                for mid in mod_map.keys() {
                    if !memo.contains_key(mid) {
                        errors.push(format!("顶层无法到达孤立模块: {mid}"));
                    }
                }
            }
        } else {
            errors.push("hierarchy.modules 必须为数组".into());
        }
    } else if needs_hierarchy {
        errors.push(format!("profile={profile} 必须声明 hierarchy（含 top 与 complete）"));
    }

    // Verify all referenced files exist on disk with exact case, no symlinks, no LFS pointers
    for rel in &paths_to_verify {
        if let Err(e) = check_local_file(root, rel) {
            errors.push(e);
        }
    }

    // Probe local Git readiness (informational warnings during `check`)
    let git = probe_git_repo(root);
    if let Some(ref g) = git {
        if g.is_dirty {
            warnings.push("本地 Git 工作区有未提交改动；发布前请先 git commit 并 push 到你的 GitHub 仓库。".into());
        }
        if g.head_pushed == Some(false) {
            warnings.push(format!(
                "当前提交 {} 尚未推送到远端 origin，发布前请先执行 git push。",
                &g.commit_sha[..8]
            ));
        }
        if let Some(login) = expected_login {
            if !g.owner.eq_ignore_ascii_case(login) {
                warnings.push(format!(
                    "远端仓库所有者 @{} 与当前登录账号 @{} 不一致，社区发布仅允许提交本人名下公开仓库。",
                    g.owner, login
                ));
            }
        }
    } else {
        warnings.push("未检测到指向 github.com 的 git origin；发布到 ChipHub 前请先初始化仓库并推送到个人 GitHub。".into());
    }

    let passed = errors.is_empty() && violations.is_empty();
    Ok((
        DesignCheckReport {
            manifest_path: manifest_path.display().to_string(),
            root: root.display().to_string(),
            passed,
            design_id,
            name,
            profile,
            kind,
            license,
            view_count,
            path_count: paths_to_verify.len(),
            module_count,
            has_challenge,
            git,
            warnings,
            errors,
        },
        violations,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_and_ssh_github_remotes() {
        assert_eq!(
            parse_github_remote("git@github.com:alice-ic/n2s-ldo.git"),
            Some(("alice-ic".into(), "n2s-ldo".into()))
        );
        assert_eq!(
            parse_github_remote("https://github.com/alice-ic/n2s-ldo.git"),
            Some(("alice-ic".into(), "n2s-ldo".into()))
        );
        assert_eq!(parse_github_remote("https://gitlab.com/a/b.git"), None);
    }

    #[test]
    fn scaffolds_and_validates_chipviewer_schematic_json_project() {
        let tmp = std::env::temp_dir().join(format!("oic-design-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("schematics")).unwrap();
        fs::create_dir_all(tmp.join("netlists")).unwrap();
        fs::write(tmp.join("README.md"), "# Demo LDO\n").unwrap();
        fs::write(tmp.join("LICENSE"), "Apache License Version 2.0\n").unwrap();
        fs::write(tmp.join("netlists/hldo_mos.scs"), "subckt hldo_mos vin vout vss\nends\n").unwrap();
        fs::write(
            tmp.join("schematics/hldo_mos.sch.json"),
            r#"{"topCellName":"hldo_mos","topViewName":"schematic","cells":[{"name":"hldo_mos","viewType":"schematic","shapes":{"rects":[],"polygons":[],"paths":[{"objType":5,"layer":"228/20","points":[[0,0],[1,0]],"width":0.1}],"labels":[]}}]}"#,
        )
        .unwrap();

        let init = init_design_workspace(DesignInitOptions {
            root: tmp.clone(),
            id: Some("demo-hldo".into()),
            name: Some("Demo Hybrid LDO".into()),
            kind: Some("mixed".into()),
            process: Some("OpenPDK mock180".into()),
            license: None,
            entry: None,
            mono: false,
            with_challenge: true,
            solves_challenge: Some("ISSCC-2025-4.6".into()),
            force: true,
        })
        .unwrap();
        assert_eq!(init.design_id, "demo-hldo");
        assert_eq!(init.profile, "circuit");
        assert_eq!(init.view_count, 2);
        assert_eq!(init.challenge_files.len(), 2);

        let (rep, viols) = check_design_manifest(&tmp.join("openic.design.json"), &tmp, None).unwrap();
        assert!(rep.passed, "expected pass, errors={:?}, viols={:?}", rep.errors, viols);
        assert!(rep.has_challenge);
        assert_eq!(rep.license, "Apache-2.0");

        let _ = fs::remove_dir_all(&tmp);
    }
}
