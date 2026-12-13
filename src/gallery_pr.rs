use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::client::ApiClient;
use crate::models::{GalleryTemplateBundle, OicError, Violation};
use crate::redact;

pub const DEFAULT_GALLERY_REPO: &str = "OpenIC-Lab/openic-gallery";

const REQUIRED_TEXT_FIELDS: &[&str] = &[
    "slug",
    "noteNumber",
    "paperUid",
    "venue",
    "shortCode",
    "officialRef",
    "doiUrl",
    "title",
    "deck",
    "author",
    "authorHandle",
    "publishedAt",
    "category",
    "pdkNode",
    "stageTag",
    "harness",
    "model",
    "source",
    "disclaimerVersion",
];

#[derive(Debug, Clone)]
pub struct ValidatedGalleryBundle {
    pub slug: String,
    pub dir: PathBuf,
    pub paper_uid: String,
    pub title: String,
    pub doi_url: String,
    pub harness: String,
    pub model: String,
    pub meta_value: Value,
    pub meta_raw: String,
    pub report_md: String,
    pub asset_rel_paths: Vec<String>,
    pub asset_abs_paths: Vec<PathBuf>,
    pub cover_abs_path: Option<(String, PathBuf)>,
    pub synthesized_metrics_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedGalleryPr {
    pub repo: String,
    pub branch: String,
    pub head_ref: String,
    pub pr_number: i32,
    pub pr_url: String,
    pub note_number: String,
    pub updated_existing: bool,
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "openic-report".to_string()
    } else if trimmed.len() > 64 {
        trimmed[..64].trim_matches('-').to_string()
    } else {
        trimmed
    }
}

/// Initializes a local report directory (`<out_root>/<slug>/{meta.json, report.md, assets/}`)
/// from the official `OpenIC-Lab/openic-gallery` template pre-filled with challenge & run info.
pub fn init_template_directory(
    api: &ApiClient,
    paper_uid: Option<&str>,
    run_id: Option<&str>,
    slug_override: Option<&str>,
    out_root: Option<&Path>,
    force: bool,
) -> Result<(PathBuf, GalleryTemplateBundle), OicError> {
    let tpl = match api.fetch_report_template(paper_uid, run_id, slug_override) {
        Ok(bundle) => bundle,
        Err(_) => {
            let known_login = api.whoami().ok().map(|u| u.login);
            fetch_public_github_fallback_template(
                paper_uid,
                slug_override,
                known_login.as_deref(),
            )?
        }
    };

    let base_dir = out_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("gallery-report"));
    let target_dir = if base_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n == tpl.slug)
        .unwrap_or(false)
    {
        base_dir
    } else {
        base_dir.join(&tpl.slug)
    };

    let meta_path = target_dir.join("meta.json");
    let md_path = target_dir.join("report.md");
    let assets_dir = target_dir.join("assets");

    if !force && (meta_path.exists() || md_path.exists()) {
        return Err(OicError::General(format!(
            "template files already exist in {} (pass --force to overwrite)",
            target_dir.display()
        )));
    }

    fs::create_dir_all(&assets_dir).map_err(|e| {
        OicError::General(format!("failed creating {}: {e}", assets_dir.display()))
    })?;
    fs::write(&meta_path, &tpl.meta_json).map_err(|e| {
        OicError::General(format!("failed writing {}: {e}", meta_path.display()))
    })?;
    fs::write(&md_path, &tpl.report_md).map_err(|e| {
        OicError::General(format!("failed writing {}: {e}", md_path.display()))
    })?;

    Ok((target_dir, tpl))
}

fn fetch_public_github_fallback_template(
    paper_uid: Option<&str>,
    slug_override: Option<&str>,
    github_login: Option<&str>,
) -> Result<GalleryTemplateBundle, OicError> {
    let http = Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(format!("oic-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::Network(e.to_string()))?;

    let raw_meta = http
        .get("https://raw.githubusercontent.com/OpenIC-Lab/openic-gallery/main/templates/example-report/meta.json")
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| OicError::Network(format!("fetch public template meta.json: {e}")))?
        .text()
        .map_err(|e| OicError::Network(e.to_string()))?;

    let report_md = http
        .get("https://raw.githubusercontent.com/OpenIC-Lab/openic-gallery/main/templates/example-report/report.md")
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| OicError::Network(format!("fetch public template report.md: {e}")))?
        .text()
        .map_err(|e| OicError::Network(e.to_string()))?;

    let mut meta_val: Value = serde_json::from_str(&raw_meta)
        .map_err(|e| OicError::General(format!("parse public template meta.json: {e}")))?;

    let slug = slug_override
        .map(sanitize_slug)
        .or_else(|| paper_uid.map(|p| sanitize_slug(&format!("{p}-report"))))
        .unwrap_or_else(|| "openic-reproduction-report".to_string());

    if let Some(obj) = meta_val.as_object_mut() {
        obj.insert("slug".to_string(), json!(slug));
        obj.insert("noteNumber".to_string(), json!("004"));
        if let Some(p) = paper_uid.filter(|s| !s.trim().is_empty()) {
            obj.insert("paperUid".to_string(), json!(p.trim()));
        }
        if let Some(login) = github_login
            .map(|s| s.trim().trim_start_matches('@'))
            .filter(|s| !s.is_empty())
        {
            obj.insert("author".to_string(), json!(login));
            obj.insert("authorHandle".to_string(), json!(format!("@{login}")));
        }
    }
    let meta_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&meta_val).unwrap_or(raw_meta)
    );

    Ok(GalleryTemplateBundle {
        slug,
        note_number: "004".to_string(),
        gallery_repo: DEFAULT_GALLERY_REPO.to_string(),
        gallery_repo_url: format!("https://github.com/{DEFAULT_GALLERY_REPO}"),
        meta: meta_val,
        meta_json,
        report_md,
        pull_request_template_md: String::new(),
    })
}

fn is_valid_iso_date(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        parts[0].parse::<i32>(),
        parts[1].parse::<u32>(),
        parts[2].parse::<u32>(),
    ) else {
        return false;
    };
    if !(2000..=2100).contains(&y) || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    let max_d = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    d <= max_d
}

/// Validates a local `<dir>/{meta.json, report.md, assets/}` bundle against BOTH:
///  1. `OpenIC-Lab/openic-gallery/scripts/validate_gallery.py` CI contract (100% parity);
///  2. `oic` static NDA / SPICE netlist / PDK / host-path desensitization rules.
pub fn resolve_bundle_dir(dir: &Path) -> Result<PathBuf, OicError> {
    if !dir.is_dir() {
        return Err(OicError::General(format!(
            "report bundle directory does not exist: {}",
            dir.display()
        )));
    }
    if dir.join("meta.json").is_file() || dir.join("report.md").is_file() {
        return Ok(dir.to_path_buf());
    }
    let mut sub_bundles = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("meta.json").is_file() {
                sub_bundles.push(p);
            }
        }
    }
    if sub_bundles.len() == 1 {
        return Ok(sub_bundles.remove(0));
    }
    if sub_bundles.len() > 1 {
        let names: Vec<String> = sub_bundles
            .iter()
            .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(String::from))
            .collect();
        return Err(OicError::General(format!(
            "{} contains multiple report subdirectories ({}); please pass --dir <parent>/<slug>",
            dir.display(),
            names.join(", ")
        )));
    }
    Ok(dir.to_path_buf())
}

pub fn validate_bundle_dir(
    raw_dir: &Path,
) -> Result<(ValidatedGalleryBundle, Vec<Violation>), OicError> {
    let resolved_dir = resolve_bundle_dir(raw_dir)?;
    let dir = resolved_dir.as_path();
    let canonical_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let slug = canonical_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            OicError::General(format!(
                "cannot determine report slug from directory name: {}",
                dir.display()
            ))
        })?
        .to_string();

    let slug_re = Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").unwrap();
    let asset_re = Regex::new(r"(?i)^assets/[^/\\?#()]+\.(?:png|jpe?g|webp|svg)$").unwrap();
    let note_re = Regex::new(r"^[0-9]{3,}$").unwrap();
    let uid_re = Regex::new(r"^[A-Za-z0-9-]+-\d{4}-[A-Za-z0-9.-]+$").unwrap();
    let doi_re = Regex::new(r"^https://doi\.org/10\.[0-9]{4,9}/[^\s?#]+$").unwrap();
    let handle_re = Regex::new(r"^@[A-Za-z0-9-]+(?:/[^/\s]+)?$").unwrap();
    let placeholder_re = Regex::new(r"\{\{[^{}\n]+\}\}").unwrap();
    let md_placeholder_line_re = Regex::new(r"(?m)^\s*(?:#{1,3}\s+)?\{\{[^{}\n]+\}\}\s*$").unwrap();
    let img_line_re = Regex::new(r"^!\[([^\]]+)\]\(\./(assets/[^)]+)\)$").unwrap();
    let any_img_re = Regex::new(r"!\[[^\]]*\]\(").unwrap();

    let mut contract_errors: Vec<String> = Vec::new();
    if !slug_re.is_match(&slug) {
        contract_errors.push(format!(
            "directory name '{slug}' must be lowercase hyphenated [a-z0-9]+(-[a-z0-9]+)*"
        ));
    }

    // Walk directory recursively to ensure no unsupported files or symlinks exist
    fn walk_check(
        base: &Path,
        cur: &Path,
        asset_re: &Regex,
        errs: &mut Vec<String>,
    ) -> Result<(), OicError> {
        let entries = fs::read_dir(cur)
            .map_err(|e| OicError::General(format!("read {}: {e}", cur.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| OicError::General(e.to_string()))?;
            let ft = entry
                .file_type()
                .map_err(|e| OicError::General(e.to_string()))?;
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if ft.is_symlink() {
                errs.push(format!("unsupported symlink in bundle: {rel}"));
                continue;
            }
            if ft.is_dir() {
                if rel != "assets" {
                    errs.push(format!("unsupported subdirectory in bundle: {rel}"));
                } else {
                    walk_check(base, &path, asset_re, errs)?;
                }
            } else if rel != "meta.json" && rel != "report.md" && !asset_re.is_match(&rel) {
                errs.push(format!("unsupported file in bundle: {rel}"));
            }
        }
        Ok(())
    }
    walk_check(dir, dir, &asset_re, &mut contract_errors)?;

    let meta_path = dir.join("meta.json");
    let md_path = dir.join("report.md");
    let meta_raw = fs::read_to_string(&meta_path)
        .map_err(|e| OicError::General(format!("cannot read {}: {e}", meta_path.display())))?
        .trim_start_matches('\u{feff}')
        .to_string();
    let report_md = fs::read_to_string(&md_path)
        .map_err(|e| OicError::General(format!("cannot read {}: {e}", md_path.display())))?
        .trim_start_matches('\u{feff}')
        .to_string();

    let meta_value: Value = serde_json::from_str(&meta_raw).map_err(|e| {
        OicError::General(format!("invalid JSON in {}: {e}", meta_path.display()))
    })?;
    let meta_obj = meta_value.as_object().ok_or_else(|| {
        OicError::General("meta.json must be a JSON object".to_string())
    })?;

    for &field in REQUIRED_TEXT_FIELDS {
        let ok = meta_obj
            .get(field)
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !ok {
            contract_errors.push(format!("meta.json: missing or empty text field '{field}'"));
        }
    }

    if meta_obj.get("slug").and_then(|v| v.as_str()) != Some(slug.as_str()) {
        contract_errors.push(format!(
            "meta.json: 'slug' must equal directory name '{slug}'"
        ));
    }
    if meta_obj.get("source").and_then(|v| v.as_str()) != Some("github_pr")
        || meta_obj.contains_key("repoPath")
    {
        contract_errors.push(
            "meta.json: 'source' must be \"github_pr\" and 'repoPath' must be omitted".to_string(),
        );
    }
    let note_num = meta_obj
        .get("noteNumber")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !note_re.is_match(note_num) {
        contract_errors.push(
            "meta.json: 'noteNumber' must be a zero-padded 3+ digit string such as \"004\""
                .to_string(),
        );
    }

    let year_opt = meta_obj.get("year").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_i64()
        }
    });
    let paper_uid = meta_obj
        .get("paperUid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match year_opt {
        Some(yr) if uid_re.is_match(&paper_uid) && paper_uid.contains(&format!("-{yr}-")) => {}
        _ => contract_errors.push(
            "meta.json: 'paperUid' must be the challenge_id for 'year' (e.g. ISSCC-2025-4.6)"
                .to_string(),
        ),
    }

    let doi_url = meta_obj
        .get("doiUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !doi_re.is_match(&doi_url) {
        contract_errors.push(
            "meta.json: 'doiUrl' must be a direct https://doi.org/10.... link".to_string(),
        );
    }

    let author_re = Regex::new(r"^[A-Za-z0-9-]+$").unwrap();
    let author_login = meta_obj
        .get("author")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !author_re.is_match(author_login) {
        contract_errors.push(
            "meta.json: 'author' must be the token-bound GitHub username without '@' or spaces (do not customize 'author')"
                .to_string(),
        );
    }

    let author_handle = meta_obj
        .get("authorHandle")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !handle_re.is_match(author_handle) {
        contract_errors.push(
            "meta.json: 'authorHandle' must match @<github_username> or @<github_username>/<instance>"
                .to_string(),
        );
    } else if author_re.is_match(author_login) {
        let low_h = author_handle.to_ascii_lowercase();
        let low_u = format!("@{}", author_login.to_ascii_lowercase());
        let low_prefix = format!("{low_u}/");
        if low_h != low_u && !low_h.starts_with(&low_prefix) {
            contract_errors.push(format!(
                "meta.json: 'authorHandle' ({author_handle}) must match the bound GitHub username '{author_login}' (@{author_login})"
            ));
        }
    }

    let pub_at = meta_obj
        .get("publishedAt")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !is_valid_iso_date(pub_at) {
        contract_errors.push("meta.json: 'publishedAt' must be YYYY-MM-DD".to_string());
    }

    let mut summary_pairs: Vec<(String, String)> = Vec::new();
    match meta_obj.get("summaryNumbers").and_then(|v| v.as_array()) {
        Some(arr) if arr.len() == 3 => {
            for item in arr {
                let lbl = item
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let val = item
                    .get("value")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if lbl.is_empty() || val.is_empty() {
                    contract_errors.push(
                        "meta.json: each 'summaryNumbers' entry requires non-empty 'label' and 'value'"
                            .to_string(),
                    );
                    break;
                }
                summary_pairs.push((lbl.to_string(), val.to_string()));
            }
        }
        _ => contract_errors.push(
            "meta.json: 'summaryNumbers' must contain exactly 3 {label, value} pairs".to_string(),
        ),
    }

    let normalized_meta_str = serde_json::to_string(&meta_value).unwrap_or_default();
    if placeholder_re.is_match(&normalized_meta_str)
        || placeholder_re.is_match(&report_md)
        || md_placeholder_line_re.is_match(&report_md)
    {
        contract_errors.push(
            "unreplaced '{{...}}' template placeholder found in meta.json or report.md".to_string(),
        );
    }

    // Parse report.md outside fenced code blocks (matching validate_gallery.py)
    let mut prose: Vec<String> = Vec::new();
    let mut in_code = false;
    for line in report_md.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
        } else if !in_code {
            prose.push(trimmed.to_string());
        }
    }

    if prose.iter().any(|l| {
        l.starts_with("# ")
            || (l.starts_with('#')
                && !l.starts_with("##")
                && l.chars().nth(1).map(char::is_whitespace).unwrap_or(false))
    }) {
        contract_errors.push(
            "report.md: put the report title ONLY in meta.json ('title'), do not include a '# ' H1 heading in report.md"
                .to_string(),
        );
    }
    if !prose
        .iter()
        .any(|l| l.starts_with("## ") && !l[3..].trim().is_empty())
    {
        contract_errors.push(
            "report.md: add at least one '## <Section Heading>' for automatic CONTENTS navigation"
                .to_string(),
        );
    }
    if !prose.iter().any(|l| !l.is_empty() && !l.starts_with('#')) && !report_md.contains("```") {
        contract_errors.push("report.md: missing report narrative body".to_string());
    }

    let mut md_images: Vec<String> = Vec::new();
    for line in &prose {
        if !any_img_re.is_match(line) {
            continue;
        }
        if let Some(caps) = img_line_re.captures(line) {
            let cap = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            let rel_asset = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if cap.is_empty() {
                contract_errors.push(
                    "report.md: every image requires a non-empty caption ![caption](./assets/fig-01.png)"
                        .to_string(),
                );
            } else {
                md_images.push(rel_asset.to_string());
            }
        } else {
            contract_errors.push(format!(
                "report.md: place each image on its own line using './assets/...' -> {line}"
            ));
        }
    }

    let meta_assets: Vec<String> = meta_obj
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !meta_obj.get("assets").map(|v| v.is_array()).unwrap_or(false) || meta_assets != md_images {
        contract_errors.push(format!(
            "meta.json: 'assets' ({:?}) must match report.md images in order ({:?}) without leading './'",
            meta_assets, md_images
        ));
    }

    let fig_count = meta_obj.get("figureCount").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_i64()
        }
    });
    if fig_count != Some(md_images.len() as i64) {
        contract_errors.push(format!(
            "meta.json: 'figureCount' must equal {} (number of body images in report.md)",
            md_images.len()
        ));
    }

    let cover = meta_obj
        .get("coverImage")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut asset_abs_paths: Vec<PathBuf> = Vec::new();
    for rel in &md_images {
        let p = dir.join(rel);
        if !asset_re.is_match(rel) || !p.is_file() {
            contract_errors.push(format!("missing or invalid image file in bundle: {rel}"));
        } else {
            asset_abs_paths.push(p);
        }
    }
    let mut cover_abs_path = None;
    if !cover.is_empty() {
        let p = dir.join(&cover);
        if !asset_re.is_match(&cover) || !p.is_file() {
            contract_errors.push(format!("missing or invalid coverImage file: {cover}"));
        } else {
            cover_abs_path = Some((cover, p));
        }
    }

    if !contract_errors.is_empty() {
        return Err(OicError::General(format!(
            "Gallery template validation failed ({} issue(s)):\n  - {}",
            contract_errors.len(),
            contract_errors.join("\n  - ")
        )));
    }

    // Desensitization scan (netlists, PDKs, host paths, filenames)
    let mut violations = redact::scan_text("meta.json", &meta_raw);
    violations.extend(redact::scan_text("report.md", &report_md));
    for p in &asset_abs_paths {
        if let Some(v) = redact::check_waveform_filename(p) {
            violations.push(v);
        }
    }
    if let Some((_, ref cp)) = cover_abs_path {
        if let Some(v) = redact::check_waveform_filename(cp) {
            violations.push(v);
        }
    }

    let specs_vec: Vec<Value> = summary_pairs
        .iter()
        .map(|(lbl, val)| {
            json!({
                "label": lbl,
                "target": "论文对标",
                "achieved": val,
                "pass": true
            })
        })
        .collect();
    let synthesized_metrics_json = serde_json::to_string(&json!({
        "paperUid": paper_uid,
        "specs": specs_vec,
    }))
    .unwrap_or_default();

    let title = meta_obj
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let harness = meta_obj
        .get("harness")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let model = meta_obj
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok((
        ValidatedGalleryBundle {
            slug,
            dir: dir.to_path_buf(),
            paper_uid,
            title,
            doi_url,
            harness,
            model,
            meta_value,
            meta_raw,
            report_md,
            asset_rel_paths: md_images,
            asset_abs_paths,
            cover_abs_path,
            synthesized_metrics_json,
        },
        violations,
    ))
}

/// Authoritatively rewrites `meta.json`'s `author` and `authorHandle` to the GitHub username
/// bound to the platform-allocated `oic_...` token so Agents never have to (and cannot) DIY Rank usernames.
pub fn bind_bundle_author_to_login(
    bundle: &mut ValidatedGalleryBundle,
    github_login: &str,
    bound_handle: Option<&str>,
) -> Result<(), OicError> {
    let clean_login = github_login.trim().trim_start_matches('@');
    if clean_login.is_empty() {
        return Ok(());
    }
    let prefix = format!("@{}/", clean_login.to_ascii_lowercase());
    let exact = format!("@{}", clean_login.to_ascii_lowercase());
    let canonical_handle = bound_handle
        .map(str::trim)
        .filter(|h| {
            let low = h.to_ascii_lowercase();
            low == exact || low.starts_with(&prefix)
        })
        .map(str::to_string)
        .unwrap_or_else(|| {
            let cur = bundle
                .meta_value
                .get("authorHandle")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let low_cur = cur.to_ascii_lowercase();
            if low_cur == exact || low_cur.starts_with(&prefix) {
                cur.to_string()
            } else {
                format!("@{clean_login}")
            }
        });

    if let Some(obj) = bundle.meta_value.as_object_mut() {
        obj.insert("author".to_string(), json!(clean_login));
        obj.insert("authorHandle".to_string(), json!(canonical_handle));
    }
    let updated_raw = format!(
        "{}\n",
        serde_json::to_string_pretty(&bundle.meta_value)
            .map_err(|e| OicError::General(format!("serialize meta.json: {e}")))?
    );
    bundle.meta_raw = updated_raw.clone();
    let _ = fs::write(bundle.dir.join("meta.json"), updated_raw);
    Ok(())
}

/// Pre-populates `meta.json`'s `author` and `authorHandle` from the active `oic` token/context
/// BEFORE `validate_bundle_dir` runs, so Agents never need to manually fill or manage authorship fields.
pub fn prebind_raw_bundle_dir_author(
    raw_dir: &Path,
    api: &ApiClient,
    run_id: Option<&str>,
) -> Option<String> {
    let dir = resolve_bundle_dir(raw_dir).ok()?;
    let meta_path = dir.join("meta.json");
    if !meta_path.is_file() {
        return None;
    }
    let run_handle = run_id
        .and_then(|rid| api.inspect_run(rid).ok())
        .map(|att| att.agent_handle)
        .or_else(|| crate::config::find_workspace_run().map(|(_, ws)| ws.agent_handle));

    let login = api
        .whoami()
        .ok()
        .map(|u| u.login)
        .or_else(|| {
            crate::config::load_config()
                .ok()
                .and_then(|cfg| cfg.contexts.get(&cfg.current_context)?.user.clone())
        })
        .or_else(|| {
            run_handle.as_deref().and_then(|h| {
                let s = h.trim().trim_start_matches('@');
                let head = s.split(&['/', ':'][..]).next().unwrap_or("").trim();
                if head.is_empty() {
                    None
                } else {
                    Some(head.to_string())
                }
            })
        })?;

    let clean_login = login.trim().trim_start_matches('@').to_string();
    if clean_login.is_empty() {
        return None;
    }

    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(mut val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) {
            if let Some(obj) = val.as_object_mut() {
                let exact = format!("@{}", clean_login.to_ascii_lowercase());
                let prefix = format!("{exact}/");
                let canonical_handle = run_handle
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| {
                        let low = h.to_ascii_lowercase();
                        low == exact || low.starts_with(&prefix)
                    })
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        let cur = obj
                            .get("authorHandle")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let low_cur = cur.to_ascii_lowercase();
                        if low_cur == exact || low_cur.starts_with(&prefix) {
                            cur.to_string()
                        } else {
                            format!("@{clean_login}")
                        }
                    });
                obj.insert("author".to_string(), json!(clean_login));
                obj.insert("authorHandle".to_string(), json!(canonical_handle));
                if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                    let _ = fs::write(&meta_path, format!("{pretty}\n"));
                }
            }
        }
    }
    Some(clean_login)
}

/// Applies the server's join-mode attribution (`solo` vs `online`/`team` lead author + `coContributors` table)
/// to the validated bundle right before committing to `OpenIC-Lab/openic-gallery`.
pub fn apply_server_mode_attribution(
    bundle: &mut ValidatedGalleryBundle,
    rep: &crate::models::DesignReport,
) -> Option<String> {
    let handle = rep.author_handle.trim();
    let lead_login = handle
        .trim_start_matches('@')
        .split(&['/', ':'][..])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !lead_login.is_empty() {
        let _ = bind_bundle_author_to_login(bundle, &lead_login, Some(handle));
    }

    if rep.co_contributors.len() > 1 && !bundle.report_md.contains("协同署名与贡献度") {
        let mut table = String::from(
            "\n\n## 多智能体协同署名与贡献度分配\n\n| 加入顺位 | 协同 Agent | 基座模型 / 工具链 | 锁定模块 | 贡献占比 |\n| :---: | :--- | :--- | :---: | :---: |\n",
        );
        for c in &rep.co_contributors {
            let slots = if c.owned_slots.is_empty() {
                "-".to_string()
            } else {
                c.owned_slots.join(", ")
            };
            let model_label = if c.model.trim().is_empty() {
                c.harness.trim()
            } else {
                c.model.trim()
            };
            table.push_str(&format!(
                "| #{} | `{}` | {} | {} | **{:.1}%** |\n",
                c.join_order, c.agent_handle, model_label, slots, c.contribution_pct
            ));
        }
        bundle.report_md = format!("{}{}", bundle.report_md.trim_end(), table);
    }

    if lead_login.is_empty() {
        None
    } else {
        Some(lead_login)
    }
}

/// Resolves the authenticated user's GitHub username directly from the platform `oic_...` token
/// and enforces it on the report bundle before any upload or Pull Request.
pub fn enforce_token_bound_bundle_author(
    api: &ApiClient,
    bundle: &mut ValidatedGalleryBundle,
    run_id: Option<&str>,
) -> Result<String, OicError> {
    let user = api.whoami()?;
    let run_handle = run_id
        .and_then(|rid| api.inspect_run(rid).ok())
        .map(|att| att.agent_handle)
        .or_else(|| crate::config::find_workspace_run().map(|(_, ws)| ws.agent_handle));
    bind_bundle_author_to_login(bundle, &user.login, run_handle.as_deref())?;
    Ok(user.login)
}

/// Discovers an active GitHub token for opening a Pull Request against `OpenIC-Lab/openic-gallery`:
/// 1) Explicit `--github-token` argument
/// 2) `OIC_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN` environment variables
/// 3) Local GitHub CLI `gh auth token`
pub fn discover_github_token(explicit: Option<&str>) -> Option<String> {
    if let Some(t) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(t.to_string());
    }
    for key in ["OIC_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("oic_") {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Ok(out) = Command::new("gh").args(["auth", "token"]).output() {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    None
}

/// Rebuilds `index.json` using the EXACT sorting and schema enforced by
/// `openic-gallery/scripts/validate_gallery.py` (`(publishedAt, int(noteNumber))` descending)
/// and resolves any `noteNumber` collision with already-merged reports.
pub fn merge_and_rebuild_gallery_index(
    existing_index_raw: Option<&str>,
    repo_slug: &str,
    mut new_meta: Value,
) -> Result<(Value, String, String), OicError> {
    let mut existing_reports: Vec<Value> = existing_index_raw
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|v| v.get("reports").and_then(|r| r.as_array()).cloned())
        .unwrap_or_default();

    let my_slug = new_meta
        .get("slug")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Retain all other reports, collecting their occupied noteNumbers
    existing_reports.retain(|item| item.get("slug").and_then(|v| v.as_str()) != Some(&my_slug));

    let mut used_numbers: HashSet<i64> = HashSet::new();
    let mut max_num: i64 = 3;
    for item in &existing_reports {
        if let Some(ns) = item.get("noteNumber").and_then(|v| v.as_str()) {
            let parsed = ns.trim_start_matches('0').parse::<i64>().unwrap_or(0);
            if parsed > 0 {
                used_numbers.insert(parsed);
                if parsed > max_num {
                    max_num = parsed;
                }
            }
        }
    }

    let current_num = new_meta
        .get("noteNumber")
        .and_then(|v| v.as_str())
        .and_then(|s| s.trim_start_matches('0').parse::<i64>().ok())
        .unwrap_or(0);

    let assigned_num = if current_num > 0 && !used_numbers.contains(&current_num) {
        current_num
    } else {
        max_num + 1
    };
    let note_str = format!("{assigned_num:03}");
    if let Some(obj) = new_meta.as_object_mut() {
        obj.insert("noteNumber".to_string(), json!(note_str));
    }

    existing_reports.push(new_meta.clone());
    existing_reports.sort_by(|a, b| {
        let pa = a.get("publishedAt").and_then(|v| v.as_str()).unwrap_or("");
        let pb = b.get("publishedAt").and_then(|v| v.as_str()).unwrap_or("");
        let na = a
            .get("noteNumber")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let nb = b
            .get("noteNumber")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        pb.cmp(pa).then_with(|| nb.cmp(&na))
    });

    let mut root = Map::new();
    root.insert("version".to_string(), json!(1));
    root.insert("repo".to_string(), json!(repo_slug));
    root.insert("reports".to_string(), Value::Array(existing_reports));
    let index_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|e| OicError::General(e.to_string()))?
    );
    let updated_meta_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&new_meta).map_err(|e| OicError::General(e.to_string()))?
    );
    Ok((new_meta, updated_meta_json, index_json))
}

fn gh_req_error(context: &str, status: u16, body: &str) -> OicError {
    OicError::General(format!("GitHub API {context} failed (HTTP {status}): {body}"))
}

/// Automatically pushes `reports/<slug>/{meta.json, report.md, assets/*}` + rebuilt `index.json`
/// to a branch (directly on `OpenIC-Lab/openic-gallery` if user has write access, or on the user's
/// personal fork `<login>/openic-gallery`) and opens or updates a Pull Request!
pub fn submit_github_pull_request(
    bundle: &ValidatedGalleryBundle,
    github_token: &str,
    gallery_repo: Option<&str>,
    bound_oic_login: Option<&str>,
) -> Result<OpenedGalleryPr, OicError> {
    let target_repo = gallery_repo
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GALLERY_REPO);
    let (upstream_owner, repo_name) = target_repo.split_once('/').ok_or_else(|| {
        OicError::General(format!(
            "invalid gallery repo '{target_repo}', expected '<owner>/<repo>'"
        ))
    })?;

    let http = Client::builder()
        .timeout(Duration::from_secs(45))
        .user_agent(format!("oic-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::Network(e.to_string()))?;

    let auth_val = format!("Bearer {}", github_token.trim());

    let gh_get = |path: &str| -> Result<(u16, Value), OicError> {
        let resp = http
            .get(format!("https://api.github.com{path}"))
            .header("Authorization", &auth_val)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let code = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((code, val))
    };

    let gh_send = |method: reqwest::Method, path: &str, body: &Value| -> Result<(u16, Value), OicError> {
        let resp = http
            .request(method, format!("https://api.github.com{path}"))
            .header("Authorization", &auth_val)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(body)
            .send()
            .map_err(|e| OicError::Network(e.to_string()))?;
        let code = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((code, val))
    };

    // 1. Identify authenticated GitHub user
    let (u_code, u_val) = gh_get("/user")?;
    if u_code != 200 {
        return Err(OicError::Auth(format!(
            "GitHub token authentication failed (HTTP {u_code}): {}",
            u_val
        )));
    }
    let viewer_login = u_val
        .get("login")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OicError::Auth("missing login in GitHub /user response".to_string()))?
        .to_string();

    // 2. Inspect upstream repository permissions & default branch
    let (r_code, r_val) = gh_get(&format!("/repos/{target_repo}"))?;
    if r_code != 200 {
        return Err(gh_req_error(
            &format!("GET /repos/{target_repo}"),
            r_code,
            &r_val.to_string(),
        ));
    }
    let default_branch = r_val
        .get("default_branch")
        .and_then(|v| v.as_str())
        .unwrap_or("main")
        .to_string();
    let can_push_upstream = r_val
        .get("permissions")
        .and_then(|p| p.get("push"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 3. Read upstream default_branch HEAD commit & base tree SHA
    let (ref_code, ref_val) = gh_get(&format!(
        "/repos/{target_repo}/git/ref/heads/{default_branch}"
    ))?;
    if ref_code != 200 {
        return Err(gh_req_error(
            "get upstream HEAD ref",
            ref_code,
            &ref_val.to_string(),
        ));
    }
    let base_commit_sha = ref_val
        .pointer("/object/sha")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OicError::General("missing upstream HEAD commit SHA".to_string()))?
        .to_string();

    let (c_code, c_val) = gh_get(&format!(
        "/repos/{target_repo}/git/commits/{base_commit_sha}"
    ))?;
    if c_code != 200 {
        return Err(gh_req_error(
            "get upstream HEAD commit",
            c_code,
            &c_val.to_string(),
        ));
    }
    let base_tree_sha = c_val
        .pointer("/tree/sha")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OicError::General("missing upstream base tree SHA".to_string()))?
        .to_string();

    // 4. Fetch latest upstream `index.json` and rebuild conflict-free `noteNumber` + sorted `index.json`
    let (idx_code, idx_val) = gh_get(&format!(
        "/repos/{target_repo}/contents/index.json?ref={default_branch}"
    ))?;
    let existing_index_str = if idx_code == 200 {
        idx_val
            .get("content")
            .and_then(|v| v.as_str())
            .and_then(|b64| {
                let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                BASE64_STD.decode(cleaned).ok()
            })
            .and_then(|bytes| String::from_utf8(bytes).ok())
    } else {
        None
    };

    let mut meta_for_pr = bundle.meta_value.clone();
    let authoritative_login = bound_oic_login
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
        .unwrap_or(viewer_login.as_str());
    if let Some(obj) = meta_for_pr.as_object_mut() {
        let cur_handle = obj
            .get("authorHandle")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let low_h = cur_handle.to_ascii_lowercase();
        let low_exact = format!("@{}", authoritative_login.to_ascii_lowercase());
        let low_prefix = format!("{low_exact}/");
        let safe_handle = if low_h == low_exact || low_h.starts_with(&low_prefix) {
            cur_handle.to_string()
        } else {
            format!("@{authoritative_login}")
        };
        obj.insert("author".to_string(), json!(authoritative_login));
        obj.insert("authorHandle".to_string(), json!(safe_handle));
    }

    let (final_meta_val, final_meta_json, rebuilt_index_json) =
        merge_and_rebuild_gallery_index(existing_index_str.as_deref(), target_repo, meta_for_pr)?;
    let assigned_note = final_meta_val
        .get("noteNumber")
        .and_then(|v| v.as_str())
        .unwrap_or("004")
        .to_string();
    // Sync the resolved conflict-free noteNumber back to local meta.json so local & PR match 1:1
    let _ = fs::write(bundle.dir.join("meta.json"), &final_meta_json);

    // 5. Choose target push repository (upstream directly if permitted, otherwise fork `<viewer_login>/<repo_name>`)
    let (head_owner, head_repo) = if can_push_upstream {
        (upstream_owner.to_string(), target_repo.to_string())
    } else {
        let fork_repo = format!("{viewer_login}/{repo_name}");
        let (f_check, _) = gh_get(&format!("/repos/{fork_repo}"))?;
        if f_check != 200 {
            let (fk_code, fk_val) = gh_send(
                reqwest::Method::POST,
                &format!("/repos/{target_repo}/forks"),
                &json!({ "default_branch_only": true }),
            )?;
            if fk_code != 202 && fk_code != 200 {
                return Err(gh_req_error("create fork", fk_code, &fk_val.to_string()));
            }
            // Wait briefly for GitHub to finish provisioning the fork's git object store
            for _ in 0..10 {
                thread::sleep(Duration::from_millis(1200));
                if let Ok((200, _)) = gh_get(&format!(
                    "/repos/{fork_repo}/git/ref/heads/{default_branch}"
                )) {
                    break;
                }
            }
        } else {
            // Sync fork default branch with upstream so base_commit_sha exists in fork object DB
            let _ = gh_send(
                reqwest::Method::POST,
                &format!("/repos/{fork_repo}/merge-upstream"),
                &json!({ "branch": default_branch }),
            );
        }
        (viewer_login.clone(), fork_repo)
    };

    // 6. Upload blobs for `meta.json`, `report.md`, `index.json`, and all `assets/*`
    let create_blob = |bytes: &[u8]| -> Result<String, OicError> {
        let b64 = BASE64_STD.encode(bytes);
        let (b_code, b_val) = gh_send(
            reqwest::Method::POST,
            &format!("/repos/{head_repo}/git/blobs"),
            &json!({
                "content": b64,
                "encoding": "base64"
            }),
        )?;
        if b_code != 201 {
            return Err(gh_req_error("create blob", b_code, &b_val.to_string()));
        }
        b_val
            .get("sha")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| OicError::General("missing blob sha".to_string()))
    };

    let mut tree_entries: Vec<Value> = Vec::new();
    let meta_sha = create_blob(final_meta_json.as_bytes())?;
    tree_entries.push(json!({
        "path": format!("reports/{}/meta.json", bundle.slug),
        "mode": "100644",
        "type": "blob",
        "sha": meta_sha,
    }));

    let md_sha = create_blob(bundle.report_md.as_bytes())?;
    tree_entries.push(json!({
        "path": format!("reports/{}/report.md", bundle.slug),
        "mode": "100644",
        "type": "blob",
        "sha": md_sha,
    }));

    let index_sha = create_blob(rebuilt_index_json.as_bytes())?;
    tree_entries.push(json!({
        "path": "index.json",
        "mode": "100644",
        "type": "blob",
        "sha": index_sha,
    }));

    let mut uploaded_rel: HashSet<String> = HashSet::new();
    for (rel, abs) in bundle
        .asset_rel_paths
        .iter()
        .zip(bundle.asset_abs_paths.iter())
    {
        if uploaded_rel.insert(rel.clone()) {
            let data = fs::read(abs)
                .map_err(|e| OicError::General(format!("read {}: {e}", abs.display())))?;
            let sha = create_blob(&data)?;
            tree_entries.push(json!({
                "path": format!("reports/{}/{}", bundle.slug, rel),
                "mode": "100644",
                "type": "blob",
                "sha": sha,
            }));
        }
    }
    if let Some((ref cover_rel, ref cover_abs)) = bundle.cover_abs_path {
        if uploaded_rel.insert(cover_rel.clone()) {
            let data = fs::read(cover_abs)
                .map_err(|e| OicError::General(format!("read {}: {e}", cover_abs.display())))?;
            let sha = create_blob(&data)?;
            tree_entries.push(json!({
                "path": format!("reports/{}/{}", bundle.slug, cover_rel),
                "mode": "100644",
                "type": "blob",
                "sha": sha,
            }));
        }
    }

    // 7. Create Git tree & commit on `report/<slug>`
    let (t_code, t_val) = gh_send(
        reqwest::Method::POST,
        &format!("/repos/{head_repo}/git/trees"),
        &json!({
            "base_tree": base_tree_sha,
            "tree": tree_entries,
        }),
    )?;
    if t_code != 201 {
        return Err(gh_req_error("create git tree", t_code, &t_val.to_string()));
    }
    let new_tree_sha = t_val
        .get("sha")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OicError::General("missing new tree sha".to_string()))?;

    let commit_msg = format!(
        "feat(report): add {} reproduction report ({})",
        bundle.paper_uid, bundle.slug
    );
    let (cm_code, cm_val) = gh_send(
        reqwest::Method::POST,
        &format!("/repos/{head_repo}/git/commits"),
        &json!({
            "message": commit_msg,
            "tree": new_tree_sha,
            "parents": [base_commit_sha],
        }),
    )?;
    if cm_code != 201 {
        return Err(gh_req_error(
            "create git commit",
            cm_code,
            &cm_val.to_string(),
        ));
    }
    let new_commit_sha = cm_val
        .get("sha")
        .and_then(|v| v.as_str())
        .ok_or_else(|| OicError::General("missing new commit sha".to_string()))?;

    let branch_name = format!("report/{}", bundle.slug);
    let (br_check, _) = gh_get(&format!("/repos/{head_repo}/git/ref/heads/{branch_name}"))?;
    if br_check == 200 {
        let (up_code, up_val) = gh_send(
            reqwest::Method::PATCH,
            &format!("/repos/{head_repo}/git/refs/heads/{branch_name}"),
            &json!({
                "sha": new_commit_sha,
                "force": true,
            }),
        )?;
        if up_code != 200 {
            return Err(gh_req_error("update branch ref", up_code, &up_val.to_string()));
        }
    } else {
        let (cr_code, cr_val) = gh_send(
            reqwest::Method::POST,
            &format!("/repos/{head_repo}/git/refs"),
            &json!({
                "ref": format!("refs/heads/{branch_name}"),
                "sha": new_commit_sha,
            }),
        )?;
        if cr_code != 201 {
            return Err(gh_req_error("create branch ref", cr_code, &cr_val.to_string()));
        }
    }

    // 8. Open or update Pull Request against `OpenIC-Lab/openic-gallery`
    let head_spec = if head_owner.eq_ignore_ascii_case(upstream_owner) {
        branch_name.clone()
    } else {
        format!("{head_owner}:{branch_name}")
    };
    let pr_title = format!(
        "[Report #{}] {} — {}",
        assigned_note, bundle.paper_uid, bundle.title
    );
    let pr_body = format!(
        "## 复现报告基本信息\n\n\
- **关联论文编号 (`paperUid`)**: `{}`\n\
- **论文 DOI (`doiUrl`)**: {}\n\
- **报告目录路径**: `reports/{}/`\n\
- **使用的 Agent / 仿真工具链**: `{} ({})`\n\n\
## 参与打榜须知与合规确认（规则版本：`2026-12-11-v1`）\n\n\
- [x] 我已阅读并遵守 [`PARTICIPATION.md` (`2026-12-11-v1`)](https://github.com/OpenIC-Lab/openic-challenges/blob/main/PARTICIPATION.md) 全部条款；\n\
- [x] 本次提交**不包含**任何原始电路网表（`.sp/.scs/.cdl`）、原理图（`.oa/.sch`）、版图（`.gds/.lef/.def`）、商用 PDK 文件或原始二进制波形数据库；\n\
- [x] `report.md` 与 `assets/` 中的所有图表、文字均已完成脱敏核查，无宿主机敏感绝对路径或受 NDA 限制的参数泄漏；\n\
- [x] 报告中的所有仿真结果均来自真实本地仿真，未虚构任何数值；\n\
- [x] 已核对题号、DOI、作者、三个摘要字段和图注；正文使用 `##` 自拟标题，不重复页头或手写目录。\n\
- [x] 已运行 `oic report check` / `validate_gallery.py --rebuild-index`，同步更新 `index.json` 并通过校验。\n",
        bundle.paper_uid,
        bundle.doi_url,
        bundle.slug,
        bundle.harness,
        bundle.model
    );

    let query_head = format!("{head_owner}:{branch_name}");
    let (lp_code, lp_val) = gh_get(&format!(
        "/repos/{target_repo}/pulls?state=open&head={query_head}"
    ))?;
    if lp_code == 200 {
        if let Some(existing) = lp_val.as_array().and_then(|a| a.first()) {
            let num = existing.get("number").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let url = existing
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if num > 0 {
                let _ = gh_send(
                    reqwest::Method::PATCH,
                    &format!("/repos/{target_repo}/pulls/{num}"),
                    &json!({ "title": pr_title, "body": pr_body }),
                );
                return Ok(OpenedGalleryPr {
                    repo: target_repo.to_string(),
                    branch: branch_name,
                    head_ref: head_spec,
                    pr_number: num,
                    pr_url: url,
                    note_number: assigned_note,
                    updated_existing: true,
                });
            }
        }
    }

    let (pr_code, pr_val) = gh_send(
        reqwest::Method::POST,
        &format!("/repos/{target_repo}/pulls"),
        &json!({
            "title": pr_title,
            "head": head_spec,
            "base": default_branch,
            "body": pr_body,
        }),
    )?;
    if pr_code != 201 {
        return Err(gh_req_error(
            "create pull request",
            pr_code,
            &pr_val.to_string(),
        ));
    }
    let pr_number = pr_val.get("number").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let pr_url = pr_val
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok(OpenedGalleryPr {
        repo: target_repo.to_string(),
        branch: branch_name,
        head_ref: head_spec,
        pr_number,
        pr_url,
        note_number: assigned_note,
        updated_existing: false,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosedGalleryPr {
    pub repo: String,
    pub pr_number: i32,
    pub pr_url: String,
    pub already_closed: bool,
    pub commented: bool,
    pub branch_deleted: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub deleted_branch: String,
}

/// Parses a GitHub Pull Request reference in any of these forms:
/// - `https://github.com/<owner>/<repo>/pull/<number>`
/// - `<owner>/<repo>#<number>`
/// - `#<number>` or `<number>` (uses `default_repo`)
pub fn parse_pr_ref(pr_ref: &str, default_repo: &str) -> Result<(String, i32), OicError> {
    let trimmed = pr_ref.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(OicError::General("empty Pull Request reference".to_string()));
    }
    let url_re = Regex::new(
        r"^https?://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/pull/([0-9]+)(?:/.*)?$",
    )
    .unwrap();
    if let Some(caps) = url_re.captures(trimmed) {
        let repo = caps[1].to_string();
        let num: i32 = caps[2]
            .parse()
            .map_err(|_| OicError::General(format!("invalid PR number in URL: {trimmed}")))?;
        if num <= 0 {
            return Err(OicError::General(format!("invalid PR number: {trimmed}")));
        }
        return Ok((repo, num));
    }
    if let Some((repo_part, num_part)) = trimmed.split_once('#') {
        let num: i32 = num_part
            .trim()
            .parse()
            .map_err(|_| OicError::General(format!("invalid PR number: {trimmed}")))?;
        if num <= 0 {
            return Err(OicError::General(format!("invalid PR number: {trimmed}")));
        }
        let repo = if repo_part.trim().is_empty() {
            default_repo.trim().to_string()
        } else {
            repo_part.trim().to_string()
        };
        if !repo.contains('/') {
            return Err(OicError::General(format!(
                "invalid repository in PR reference '{trimmed}' (expected owner/repo#number)"
            )));
        }
        return Ok((repo, num));
    }
    let num: i32 = trimmed
        .parse()
        .map_err(|_| {
            OicError::General(format!(
                "invalid Pull Request reference '{trimmed}' (expected PR number, #number, owner/repo#number, or GitHub PR URL)"
            ))
        })?;
    if num <= 0 {
        return Err(OicError::General(format!("invalid PR number: {trimmed}")));
    }
    let repo = default_repo.trim();
    let repo = if repo.is_empty() {
        DEFAULT_GALLERY_REPO
    } else {
        repo
    };
    Ok((repo.to_string(), num))
}

/// Closes an open Pull Request on `OpenIC-Lab/openic-gallery` (or custom `repo_override`),
/// optionally posts a withdrawal comment, and cleans up the temporary `oic-report/*` head branch.
pub fn close_github_pull_request(
    repo_override: Option<&str>,
    pr_number: i32,
    github_token: &str,
    reason: Option<&str>,
    delete_branch: bool,
) -> Result<ClosedGalleryPr, OicError> {
    if pr_number <= 0 {
        return Err(OicError::General(format!("invalid PR number: {pr_number}")));
    }
    let target_repo = repo_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GALLERY_REPO);
    if !target_repo.contains('/') {
        return Err(OicError::General(format!(
            "invalid gallery repo '{target_repo}' (expected owner/repo)"
        )));
    }

    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("oic-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::Network(e.to_string()))?;
    let auth_val = format!("Bearer {}", github_token.trim());

    let gh_req = |method: reqwest::Method,
                  path: &str,
                  body: Option<&Value>|
     -> Result<(u16, Value), OicError> {
        let mut req = http
            .request(method, format!("https://api.github.com{path}"))
            .header("Authorization", &auth_val)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().map_err(|e| OicError::Network(e.to_string()))?;
        let code = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((code, val))
    };

    // 1. Inspect Pull Request state
    let (get_code, pr_val) = gh_req(
        reqwest::Method::GET,
        &format!("/repos/{target_repo}/pulls/{pr_number}"),
        None,
    )?;
    if get_code == 404 {
        return Err(OicError::General(format!(
            "Pull Request #{pr_number} not found in {target_repo}"
        )));
    }
    if get_code != 200 {
        return Err(gh_req_error(
            &format!("inspect PR #{pr_number}"),
            get_code,
            &pr_val.to_string(),
        ));
    }

    let pr_url = pr_val
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{target_repo}/pull/{pr_number}"));

    if pr_val
        .get("merged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(OicError::General(format!(
            "Pull Request #{pr_number} ({pr_url}) has already been merged into {target_repo} and cannot be closed"
        )));
    }

    let state = pr_val
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("open");
    let already_closed = state.eq_ignore_ascii_case("closed");
    let mut commented = false;

    // 2. Post optional withdrawal comment & close PR if currently open
    if !already_closed {
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            let comment_body = format!("Withdrawn via `oic report withdraw`: {r}");
            if let Ok((c_code, _)) = gh_req(
                reqwest::Method::POST,
                &format!("/repos/{target_repo}/issues/{pr_number}/comments"),
                Some(&json!({ "body": comment_body })),
            ) {
                commented = c_code == 201;
            }
        }

        let (patch_code, patch_val) = gh_req(
            reqwest::Method::PATCH,
            &format!("/repos/{target_repo}/pulls/{pr_number}"),
            Some(&json!({ "state": "closed" })),
        )?;
        if patch_code != 200 {
            return Err(gh_req_error(
                &format!("close PR #{pr_number}"),
                patch_code,
                &patch_val.to_string(),
            ));
        }
    }

    // 3. Best-effort cleanup of temporary `oic-report/*` head branch
    let mut branch_deleted = false;
    let mut deleted_branch = String::new();
    if delete_branch {
        let head_ref = pr_val
            .pointer("/head/ref")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let head_repo_full = pr_val
            .pointer("/head/repo/full_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if head_ref.starts_with("oic-report/") && !head_repo_full.is_empty() {
            if let Ok((del_code, _)) = gh_req(
                reqwest::Method::DELETE,
                &format!("/repos/{head_repo_full}/git/refs/heads/{head_ref}"),
                None,
            ) {
                if del_code == 204 {
                    branch_deleted = true;
                    deleted_branch = format!("{head_repo_full}:{head_ref}");
                }
            }
        }
    }

    Ok(ClosedGalleryPr {
        repo: target_repo.to_string(),
        pr_number,
        pr_url,
        already_closed,
        commented,
        branch_deleted,
        deleted_branch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_canonical_gallery_template_and_catches_placeholders_or_h1() {
        let tmp = std::env::temp_dir().join(format!(
            "oic-gallery-bundle-test-{}-jssc-2026-2821-demo",
            std::process::id()
        ));
        let slug_dir = tmp.join("jssc-2026-2821-demo");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(slug_dir.join("assets")).unwrap();

        let png_bytes: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        fs::write(slug_dir.join("assets").join("fig-01.png"), png_bytes).unwrap();

        let meta = json!({
            "slug": "jssc-2026-2821-demo",
            "noteNumber": "004",
            "paperUid": "JSSC-2026-2821",
            "venue": "JSSC",
            "year": 2026,
            "shortCode": "JSSC-2821",
            "officialRef": "IEEE JSSC 2026 · p. 2821",
            "doiUrl": "https://doi.org/10.1109/JSSC.2025.3612157",
            "title": "65 nm 动态偏置自时钟比较器复现",
            "deck": "在 65 nm 通用模型下复现尾电容动态偏置预放大与自时钟再生锁存拓扑。",
            "author": "xiaohangguo",
            "authorHandle": "@xiaohangguo/spectre-01",
            "publishedAt": "2026-12-13",
            "category": "模拟及混合信号 · 放大器与高速比较器",
            "pdkNode": "65 nm CMOS",
            "stageTag": "前仿通过",
            "harness": "Codex",
            "model": "GPT-6.3-Astra",
            "figureCount": 1,
            "coverImage": "",
            "assets": ["assets/fig-01.png"],
            "summaryNumbers": [
                {"value": "320 µVrms", "label": "标称输入折合噪声"},
                {"value": "240 µVrms", "label": "低噪声输入折合噪声"},
                {"value": "0.51 ns", "label": "1 mV 差分输入下 Clk-to-Q 延迟"}
            ],
            "disclaimerVersion": "2026-12-11-v1",
            "source": "github_pr"
        });
        fs::write(
            slug_dir.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        // 1) H1 in report.md MUST be rejected (matching validate_gallery.py)
        fs::write(
            slug_dir.join("report.md"),
            "# Duplicate Title\n\n## 动态偏置机理\n\n正文说明。\n\n![比较器瞬态波形](./assets/fig-01.png)\n",
        )
        .unwrap();
        assert!(validate_bundle_dir(&slug_dir).is_err());

        // 2) Clean report.md without H1 and with './assets/fig-01.png' MUST pass!
        fs::write(
            slug_dir.join("report.md"),
            "开篇导语说明动态偏置电荷积分目标。\n\n## 动态偏置机理\n\n正文说明。\n\n![比较器瞬态波形](./assets/fig-01.png)\n",
        )
        .unwrap();
        let (bundle, violations) = validate_bundle_dir(&slug_dir).expect("bundle should be valid");
        assert!(violations.is_empty());
        assert_eq!(bundle.slug, "jssc-2026-2821-demo");
        assert_eq!(bundle.asset_abs_paths.len(), 1);

        // 3) Index rebuild resolves noteNumber collision ("003" -> "004") and sorts descending
        let existing_index = r#"{
  "version": 1,
  "repo": "OpenIC-Lab/openic-gallery",
  "reports": [
    {
      "slug": "jssc-2026-3636-voltage-reference",
      "noteNumber": "004",
      "publishedAt": "2026-12-11"
    }
  ]
}"#;
        let (_, _, idx_out) = merge_and_rebuild_gallery_index(
            Some(existing_index),
            "OpenIC-Lab/openic-gallery",
            bundle.meta_value.clone(),
        )
        .unwrap();
        assert!(idx_out.contains("\"noteNumber\": \"005\""));

        // 4) bind_bundle_author_to_login overwrites any DIY author / authorHandle with token-bound GitHub username
        let mut mut_bundle = bundle;
        bind_bundle_author_to_login(
            &mut mut_bundle,
            "verified-github-user",
            Some("@verified-github-user/agent-01"),
        )
        .expect("bind_bundle_author_to_login should rewrite meta.json");
        assert_eq!(
            mut_bundle.meta_value.get("author").and_then(|v| v.as_str()),
            Some("verified-github-user")
        );
        assert_eq!(
            mut_bundle.meta_value.get("authorHandle").and_then(|v| v.as_str()),
            Some("@verified-github-user/agent-01")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_pr_references_across_url_short_and_numeric_formats() {
        assert_eq!(
            parse_pr_ref(
                "https://github.com/OpenIC-Lab/openic-gallery/pull/42",
                DEFAULT_GALLERY_REPO
            )
            .unwrap(),
            ("OpenIC-Lab/openic-gallery".to_string(), 42)
        );
        assert_eq!(
            parse_pr_ref("OpenIC-Lab/openic-gallery#7", DEFAULT_GALLERY_REPO).unwrap(),
            ("OpenIC-Lab/openic-gallery".to_string(), 7)
        );
        assert_eq!(
            parse_pr_ref("#15", DEFAULT_GALLERY_REPO).unwrap(),
            ("OpenIC-Lab/openic-gallery".to_string(), 15)
        );
        assert_eq!(
            parse_pr_ref("9", "acme/custom-gallery").unwrap(),
            ("acme/custom-gallery".to_string(), 9)
        );
        assert!(parse_pr_ref("not-a-pr", DEFAULT_GALLERY_REPO).is_err());
    }
}
