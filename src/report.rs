//! Local report authoring and the public GitHub links accepted by OpenIC.
//! A local report is deliberately not serializable as a submission.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use regex::Regex;
use serde::Serialize;

use crate::models::{OicError, Violation};
use crate::redact;

#[derive(Debug, clap::Args, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLinks {
    /// Permanent GitHub /blob/<40-hex-commit>/...md URL in your own public repository
    #[arg(long = "url")]
    pub source_url: String,
    /// Optional public schematic file or folder at the same repository and commit
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schematic_url: Option<String>,
    /// Optional public layout file or folder at the same repository and commit
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_url: Option<String>,
}

impl ReportLinks {
    // No HEAD, download or GitHub credentials. OpenIC checks the authenticated
    // identity against the URL owner. Untrusted values stay out of diagnostics.
    pub fn validate(&self) -> Result<(), OicError> {
        let re = Regex::new(r"^https://github\.com/([A-Za-z0-9][A-Za-z0-9-]{0,38})/([A-Za-z0-9_.-]{1,100})/(blob|tree)/([0-9a-f]{40})/(.+)$").unwrap();
        let mut expected = None;
        for (field, url) in [
            ("sourceUrl", Some(&self.source_url)),
            ("schematicUrl", self.schematic_url.as_ref()),
            ("layoutUrl", self.layout_url.as_ref()),
        ] {
            let Some(url) = url else { continue };
            let invalid = || {
                OicError::General(format!(
                "{field} must be a GitHub permalink pinned to a full commit SHA. Use https://github.com/<login>/<repo>/blob/<40 lowercase hex digits>/report.md without credentials, queries or fragments."
            ))
            };
            let parts = re.captures(url).ok_or_else(invalid)?;
            if url.len() > 2048
                || url.chars().any(char::is_whitespace)
                || matches!(&parts[2], "." | "..")
                || parts[1].ends_with('-')
                || parts[1].contains("--")
                || (field == "sourceUrl"
                    && (&parts[3] != "blob" || !parts[5].to_ascii_lowercase().ends_with(".md")))
            {
                return Err(invalid());
            }
            for segment in parts[5].split('/') {
                let decoded = percent_decode_str(segment)
                    .decode_utf8()
                    .map_err(|_| invalid())?;
                if matches!(decoded.as_ref(), "" | "." | "..")
                    || decoded
                        .chars()
                        .any(|c| !c.is_alphanumeric() && !" -_.+()".contains(c))
                {
                    return Err(invalid());
                }
            }
            let key = (
                parts[1].to_ascii_lowercase(),
                parts[2].to_ascii_lowercase(),
                parts[4].to_owned(),
            );
            if expected.as_ref().is_some_and(|k| k != &key) {
                return Err(OicError::General(format!(
                    "{field} must use the same repository and commit as sourceUrl"
                )));
            }
            expected = Some(key);
        }
        Ok(())
    }
}

pub fn init_directory(
    paper: Option<&str>,
    slug: Option<&str>,
    out: Option<&Path>,
    force: bool,
) -> Result<PathBuf, OicError> {
    let paper = paper.unwrap_or("OpenIC");
    if !Regex::new(r"^[a-zA-Z0-9._-]{1,128}$")
        .unwrap()
        .is_match(paper)
    {
        return Err(OicError::General("Invalid paper UID".into()));
    }
    let default_slug = format!(
        "{}-report",
        paper
            .to_ascii_lowercase()
            .replace('.', "-")
            .replace('_', "-")
    );
    let slug = slug.unwrap_or(&default_slug);
    if !Regex::new(r"^[a-z0-9][a-z0-9-]{0,127}$")
        .unwrap()
        .is_match(slug)
    {
        return Err(OicError::General(
            "Use a short lowercase slug with letters, digits and hyphens".into(),
        ));
    }
    let root = out.unwrap_or_else(|| Path::new("gallery-report"));
    let dir = if root.file_name().and_then(|s| s.to_str()) == Some(slug) {
        root.to_path_buf()
    } else {
        root.join(slug)
    };
    let md = dir.join("report.md");
    let assets = dir.join("assets");
    if dir.is_symlink() || md.is_symlink() || assets.is_symlink() {
        return Err(OicError::General(
            "Refusing symlinks in the report directory".into(),
        ));
    }
    fs::create_dir_all(&assets)
        .map_err(|e| OicError::General(format!("Create {}: {e}", assets.display())))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .create_new(!force)
        .truncate(force)
        .open(&md)
        .map_err(|e| OicError::General(format!("Create {}: {e}", md.display())))?;
    writeln!(file, "# {paper}\n\n## Scope\n\n{{{{Reference, objectives, and design changes}}}}\n\n## Verification\n\n{{{{Methods, conditions, and measurements}}}}\n\n## Results and limitations\n\n{{{{Comparison, unresolved issues, and work not performed}}}}\n\n## Reproduction and licensing\n\n{{{{Reproduction instructions, credits, and license terms}}}}")
        .map_err(|e| OicError::General(format!("Write {}: {e}", md.display())))?;
    Ok(dir)
}

pub fn check_markdown(text: &str) -> Result<Vec<Violation>, OicError> {
    check_markdown_with_options(text, false)
}

pub fn check_markdown_with_options(text: &str, open_pdk: bool) -> Result<Vec<Violation>, OicError> {
    if text.trim().is_empty()
        || Regex::new(r"(?m)^\s*\{\{[^{}\n]+\}\}\s*$")
            .unwrap()
            .is_match(text)
    {
        return Err(OicError::General(
            "Fill in the Markdown report and replace template placeholders".into(),
        ));
    }
    Ok(if open_pdk {
        redact::scan_open_pdk_text("report.md", text)
    } else {
        redact::scan_text("report.md", text)
    })
}

pub fn check_directory(dir: &Path) -> Result<Vec<Violation>, OicError> {
    check_directory_with_options(dir, false)
}

pub fn check_directory_with_options(dir: &Path, open_pdk: bool) -> Result<Vec<Violation>, OicError> {
    // Accept the generated directory or its parent when unambiguous.
    let read_dir = |p: &Path| {
        fs::read_dir(p).map_err(|e| OicError::General(format!("Read {}: {e}", p.display())))
    };
    if dir.is_symlink() {
        return Err(OicError::General(
            "Select the report directory directly".into(),
        ));
    }
    let mut root = dir.to_path_buf();
    if !dir.join("report.md").is_file() {
        let mut candidates = read_dir(dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| !p.is_symlink() && p.join("report.md").is_file());
        root = candidates.next().ok_or_else(|| {
            OicError::General("Select a directory containing report.md or use --md <file>".into())
        })?;
        if candidates.next().is_some() {
            return Err(OicError::General(
                "Multiple reports found. Specify a single directory.".into(),
            ));
        }
    }
    let read = |p: &Path| {
        fs::read_to_string(p).map_err(|e| OicError::General(format!("Read {}: {e}", p.display())))
    };
    let mut violations = Vec::new();
    let mut assets = Vec::new();
    for entry in read_dir(&root)? {
        let path = entry.map_err(|e| OicError::General(e.to_string()))?.path();
        if path.is_symlink() {
            return Err(OicError::General(
                "Symlinks are not supported in local reports".into(),
            ));
        }
        if path == root.join("report.md") && path.is_file() {
            continue;
        }
        if path == root.join("meta.json") && path.is_file() {
            violations.extend(if open_pdk {
                redact::scan_open_pdk_text("meta.json", &read(&path)?)
            } else {
                redact::scan_text("meta.json", &read(&path)?)
            });
        } else if path == root.join("assets") && path.is_dir() {
            for asset in read_dir(&path)? {
                let p = asset.map_err(|e| OicError::General(e.to_string()))?.path();
                if p.is_symlink() || !p.is_file() {
                    return Err(OicError::General(
                        "Only regular files are supported in assets/".into(),
                    ));
                }
                if let Some(v) = redact::check_waveform_filename(&p) {
                    let allow_open_asset = open_pdk
                        && p.file_name()
                            .and_then(|s| s.to_str())
                            .map(|n| {
                                let l = n.to_ascii_lowercase();
                                l.ends_with(".sch.json")
                                    || l.ends_with(".schematic.json")
                                    || l.ends_with(".chipviewer.json")
                                    || l.ends_with(".sch")
                                    || l.ends_with(".gds")
                                    || l.ends_with(".oas")
                                    || l.ends_with(".mag")
                                    || l.ends_with(".raw")
                                    || l.ends_with(".csv")
                            })
                            .unwrap_or(false);
                    if !allow_open_asset {
                        violations.push(v);
                    }
                }
                assets.push(p);
            }
        } else {
            return Err(OicError::General(format!(
                "Unexpected file {}. Check only the report folder or use --md <file>.",
                path.display()
            )));
        }
    }
    let md = read(&root.join("report.md"))?;
    violations.extend(check_markdown_with_options(&md, open_pdk)?);
    let image = Regex::new(r"!\[[^\]]*\]\((?:\./)?(assets/[^)]+)\)").unwrap();
    for m in image.captures_iter(&md) {
        if !assets.contains(&root.join(&m[1])) {
            return Err(OicError::General(
                "Check image paths under ./assets/ in report.md".into(),
            ));
        }
    }
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn only_links_to_a_single_public_revision() {
        let base = format!("https://github.com/alice/vga/blob/{SHA}");
        let mut links = ReportLinks {
            source_url: format!("{base}/docs/report.md"),
            schematic_url: Some(format!("{base}/assets/电路%20图.png")),
            layout_url: Some(format!("https://github.com/alice/vga/tree/{SHA}/layout")),
        };
        assert!(links.validate().is_ok());
        links.layout_url = Some(format!(
            "https://github.com/alice/vga/tree/{}/layout",
            "a".repeat(40)
        ));
        assert!(links.validate().is_err());
        links.layout_url = Some(format!("https://github.com/alice/other/tree/{SHA}/layout"));
        assert!(links.validate().is_err());
        links.layout_url = None;
        for invalid in [
            format!("{base}/report.pdf"),
            format!("{base}/report.md#title"),
            format!("{base}/report.md?token=123"),
            format!("{base}/%2e%2E/report.md"),
            format!("{base}/a%2fb/report.md"),
            format!("{base}/a%0ab/report.md"),
            format!("https://a@github.com/alice/vga/blob/{SHA}/report.md"),
            format!("https://github.com/alice/vga/tree/{SHA}/report.md"),
            "https://github.com/alice/vga/blob/main/report.md".into(),
        ] {
            links.source_url = invalid;
            assert!(links.validate().is_err());
        }
    }

    #[test]
    fn drafts_and_checks_work_without_metadata_or_credentials() {
        let root = std::env::temp_dir().join(format!("oic-link-check-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let draft = init_directory(Some("JSSC-2026-123"), None, Some(&root), false).unwrap();
        assert!(check_directory(&draft).is_err());
        fs::write(
            draft.join("report.md"),
            "# Scope\n\n## Measurements\n\nGain and power.",
        )
        .unwrap();
        assert!(check_directory(&root).unwrap().is_empty());
        assert!(init_directory(Some("JSSC-2026-123"), None, Some(&root), false).is_err());
        fs::write(draft.join("report.md"), "## Failure\n\n.subckt mod a b").unwrap();
        assert!(!check_directory(&draft).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
