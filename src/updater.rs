//! Stateless self-update engine for `oic` CLI and `oic mcp`.
//!
//! Design guarantees:
//! - Zero persistent local update state (no cache files, no lockfiles).
//! - Integrity-verified via release `SHA256SUMS` + `ring::digest::SHA256` + `--version` smoke check.
//! - Atomic on-disk binary swap (`rename` in the target directory).
//! - Transparent process handoff via Unix `exec()` (preserving PID, argv, env vars, and open
//!   `stdin`/`stdout` pipes so `oic mcp` JSON-RPC and piped CLI commands upgrade seamlessly
//!   before reading a single byte from `stdin`).
//! - Never writes anything to `stdout` during auto-update (all diagnostics go to `stderr`).

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use ring::digest;
use serde::{Deserialize, Serialize};

use crate::models::OicError;

pub const DEFAULT_GITHUB_REPO: &str = "OpenIC-Lab/oic";
pub const DEFAULT_NPM_PACKAGE: &str = "@openic/oic";
pub const NPM_MIRROR_REGISTRY: &str = "https://registry.npmmirror.com";
pub const NPM_CDN_BASE: &str = "https://cdn.jsdelivr.net/npm";
const AUTO_UPDATED_ENV: &str = "OIC_AUTO_UPDATED";
const NO_AUTO_UPDATE_ENV: &str = "OIC_NO_AUTO_UPDATE";
const FORCE_AUTO_UPDATE_ENV: &str = "OIC_FORCE_AUTO_UPDATE";
const INSTALL_METHOD_ENV: &str = "OIC_INSTALL_METHOD";
const NPM_PACKAGE_ENV: &str = "OIC_NPM_PACKAGE";
const UPDATE_SOURCE_ENV: &str = "OIC_UPDATE_SOURCE";
const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB safety ceiling

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NpmPackageManager {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Npx,
}

impl NpmPackageManager {
    pub fn upgrade_command(self, pkg: &str, version_spec: &str) -> String {
        match self {
            Self::Npm => format!("npm i -g {pkg}@{version_spec}"),
            Self::Pnpm => format!("pnpm add -g {pkg}@{version_spec}"),
            Self::Yarn => format!("yarn global add {pkg}@{version_spec}"),
            Self::Bun => format!("bun add -g {pkg}@{version_spec}"),
            Self::Npx => format!("npx {pkg}@{version_spec}"),
        }
    }

    pub fn mirror_upgrade_command(self, pkg: &str, version_spec: &str) -> String {
        match self {
            Self::Npx => format!("npx --registry={NPM_MIRROR_REGISTRY} {pkg}@{version_spec}"),
            _ => format!(
                "{} --registry={NPM_MIRROR_REGISTRY}",
                self.upgrade_command(pkg, version_spec)
            ),
        }
    }
}

pub fn detect_npm_install_for(
    exe_path: Option<&Path>,
    install_method_env: Option<&str>,
    npm_pkg_env: Option<&str>,
) -> Option<(NpmPackageManager, String)> {
    let norm = exe_path
        .map(|p| p.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
        .unwrap_or_default();
    let path_is_npm = norm.contains("/node_modules/@openic/oic-")
        || norm.contains("/node_modules/@openic/oic/");
    let env_is_npm = install_method_env
        .map(|v| v.trim().eq_ignore_ascii_case("npm"))
        .unwrap_or(false);

    if !path_is_npm && !env_is_npm {
        return None;
    }

    let pm = if norm.contains("/_npx/") {
        NpmPackageManager::Npx
    } else if norm.contains("/.pnpm/") || norm.contains("/pnpm/") {
        NpmPackageManager::Pnpm
    } else if norm.contains("/.bun/") {
        NpmPackageManager::Bun
    } else if norm.contains("/yarn/") || norm.contains("/.yarn/") {
        NpmPackageManager::Yarn
    } else {
        NpmPackageManager::Npm
    };

    let pkg = npm_pkg_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_NPM_PACKAGE)
        .to_string();

    Some((pm, pkg))
}

pub fn detect_npm_install() -> Option<(NpmPackageManager, String)> {
    let exe = env::current_exe().ok();
    let resolved = exe.as_deref().map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let method = env::var(INSTALL_METHOD_ENV).ok();
    let pkg = env::var(NPM_PACKAGE_ENV).ok();
    detect_npm_install_for(resolved.as_deref(), method.as_deref(), pkg.as_deref())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteVersionInfo {
    pub latest: String,
    #[serde(default)]
    pub min: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOutcome {
    pub current_version: String,
    pub latest_version: String,
    pub updated: bool,
    pub installed_path: Option<PathBuf>,
    pub source: String,
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn parse_semver_triple(v: &str) -> Option<(u64, u64, u64)> {
    let clean = v
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()?
        .trim();
    if clean.is_empty() {
        return None;
    }
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_semver_triple(candidate), parse_semver_triple(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// Compile-time exact mapping to the 8 official release binaries published by `.github/workflows/release.yml`.
pub fn current_platform_asset_name() -> Option<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some("oic-darwin-x86_64")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("oic-darwin-aarch64")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "musl"))]
    {
        Some("oic-linux-x86_64-musl")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(target_env = "musl")))]
    {
        Some("oic-linux-x86_64-gnu")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "musl"))]
    {
        Some("oic-linux-aarch64-musl")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64", not(target_env = "musl")))]
    {
        Some("oic-linux-aarch64-gnu")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("oic-windows-x86_64.exe")
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        Some("oic-windows-aarch64.exe")
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

/// Compile-time exact mapping to the 8 official `@openic/oic-*` npm binary packages.
/// Returns `(npm_package_name, relative_binary_path_inside_package)`.
pub fn current_platform_npm_package() -> Option<(&'static str, &'static str)> {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Some(("@openic/oic-darwin-x64", "bin/oic"))
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(("@openic/oic-darwin-arm64", "bin/oic"))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "musl"))]
    {
        Some(("@openic/oic-linux-x64-musl", "bin/oic"))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", not(target_env = "musl")))]
    {
        Some(("@openic/oic-linux-x64-gnu", "bin/oic"))
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64", target_env = "musl"))]
    {
        Some(("@openic/oic-linux-arm64-musl", "bin/oic"))
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64", not(target_env = "musl")))]
    {
        Some(("@openic/oic-linux-arm64-gnu", "bin/oic"))
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some(("@openic/oic-win32-x64", "bin/oic.exe"))
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        Some(("@openic/oic-win32-arm64", "bin/oic.exe"))
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

pub fn parse_sri_sha512(integrity: &str) -> Option<Vec<u8>> {
    for token in integrity.split_whitespace() {
        if let Some(b64) = token.strip_prefix("sha512-") {
            if let Ok(decoded) = BASE64_STANDARD.decode(b64.trim()) {
                if decoded.len() == 64 {
                    return Some(decoded);
                }
            }
        }
    }
    None
}

fn npm_registry_base() -> String {
    env::var("OIC_NPM_REGISTRY")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| NPM_MIRROR_REGISTRY.to_string())
}

fn npm_cdn_base() -> String {
    env::var("OIC_NPM_CDN_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| NPM_CDN_BASE.to_string())
}

fn env_flag_truthy(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn running_from_cargo_target_dir() -> bool {
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let s = exe.to_string_lossy().replace('\\', "/");
    s.contains("/target/debug/") || s.contains("/target/release/")
}

/// Opportunistically removes stale Windows `.exe.old` swap file left by a prior update.
pub fn cleanup_windows_old_binary() {
    #[cfg(windows)]
    {
        if let Ok(exe) = env::current_exe() {
            let old = exe.with_extension("exe.old");
            if old.is_file() {
                let _ = fs::remove_file(old);
            }
        }
    }
}

pub fn extract_tag_from_redirect_location(location: &str) -> Option<String> {
    const MARKER: &str = "/releases/tag/";
    let idx = location.rfind(MARKER)?;
    let raw = location[idx + MARKER.len()..].split(['?', '#']).next()?.trim();
    let ver = raw.trim_start_matches('v').trim();
    if parse_semver_triple(ver).is_some() {
        Some(ver.to_string())
    } else {
        None
    }
}

pub fn parse_sha256sums(contents: &str, asset_name: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?.trim().to_ascii_lowercase();
        let file = parts.next()?.trim().trim_start_matches('*');
        let file_base = Path::new(file)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(file);
        if file_base == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash);
        }
    }
    None
}

fn fetch_version_from_server(host: &str) -> Option<RemoteVersionInfo> {
    let base = host.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let client = Client::builder()
        .timeout(Duration::from_millis(2500))
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;

    let resp = client.get(format!("{base}/oic/version")).send().ok()?;
    let hdr_latest = resp
        .headers()
        .get("x-oic-latest-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| parse_semver_triple(s).is_some());
    let hdr_min = resp
        .headers()
        .get("x-oic-min-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| parse_semver_triple(s).is_some())
        .unwrap_or_default();

    if resp.status().is_success() {
        #[derive(Deserialize)]
        struct ServerVer {
            #[serde(default)]
            latest: String,
            #[serde(default)]
            min: String,
            #[serde(default)]
            repo: String,
        }
        if let Ok(parsed) = resp.json::<ServerVer>() {
            let latest = parsed
                .latest
                .trim()
                .trim_start_matches('v')
                .to_string();
            let eff_latest = if parse_semver_triple(&latest).is_some() {
                latest
            } else {
                hdr_latest.clone().unwrap_or_default()
            };
            if !eff_latest.is_empty() {
                return Some(RemoteVersionInfo {
                    latest: eff_latest,
                    min: if parsed.min.trim().is_empty() {
                        hdr_min
                    } else {
                        parsed.min.trim().trim_start_matches('v').to_string()
                    },
                    repo: if parsed.repo.trim().is_empty() {
                        DEFAULT_GITHUB_REPO.to_string()
                    } else {
                        parsed.repo.trim().trim_matches('/').to_string()
                    },
                    source: format!("{base}/oic/version"),
                });
            }
        }
    }

    if let Some(latest) = hdr_latest {
        return Some(RemoteVersionInfo {
            latest,
            min: hdr_min,
            repo: DEFAULT_GITHUB_REPO.to_string(),
            source: format!("{base} (header)"),
        });
    }
    None
}

fn fetch_version_from_github_redirect(repo: &str) -> Option<RemoteVersionInfo> {
    let clean_repo = repo.trim().trim_matches('/');
    let clean_repo = if clean_repo.is_empty() {
        DEFAULT_GITHUB_REPO
    } else {
        clean_repo
    };
    let client = Client::builder()
        .timeout(Duration::from_millis(3000))
        .redirect(Policy::none())
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    let url = format!("https://github.com/{clean_repo}/releases/latest");
    let resp = client.head(&url).send().ok()?;
    let loc = resp.headers().get("location")?.to_str().ok()?;
    let ver = extract_tag_from_redirect_location(loc)?;
    Some(RemoteVersionInfo {
        latest: ver,
        min: String::new(),
        repo: clean_repo.to_string(),
        source: url,
    })
}

fn fetch_version_from_npm_registry(repo: &str) -> Option<RemoteVersionInfo> {
    let registry = npm_registry_base();
    let url = format!("{registry}/{DEFAULT_NPM_PACKAGE}/latest");
    let client = Client::builder()
        .connect_timeout(Duration::from_millis(2500))
        .timeout(Duration::from_millis(3500))
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    #[derive(Deserialize)]
    struct NpmLatestMeta {
        #[serde(default)]
        version: String,
    }
    let resp = client.get(&url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let parsed = resp.json::<NpmLatestMeta>().ok()?;
    let ver = parsed.version.trim().trim_start_matches('v').to_string();
    parse_semver_triple(&ver)?;
    Some(RemoteVersionInfo {
        latest: ver,
        min: String::new(),
        repo: repo.to_string(),
        source: url,
    })
}

/// Queries the OpenIC server first (1 fast RTT, stateless) and optionally probes npmmirror CDN
/// and GitHub Releases when `also_probe_github` is true or the server did not report a version.
pub fn fetch_remote_version_info(host: &str, also_probe_github: bool) -> Option<RemoteVersionInfo> {
    let repo_override = env::var("OIC_GITHUB_REPO")
        .ok()
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| !s.is_empty());

    let mut best = fetch_version_from_server(host);
    let need_external = also_probe_github || best.is_none();
    if need_external {
        let probe_repo = repo_override
            .clone()
            .or_else(|| best.as_ref().map(|b| b.repo.clone()))
            .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string());
        if let Some(npm_info) = fetch_version_from_npm_registry(&probe_repo) {
            match best {
                Some(ref mut cur) => {
                    if is_newer_version(&npm_info.latest, &cur.latest) {
                        cur.latest = npm_info.latest;
                        cur.source = npm_info.source;
                    }
                }
                None => best = Some(npm_info),
            }
        }
        if let Some(gh) = fetch_version_from_github_redirect(&probe_repo) {
            match best {
                Some(ref mut cur) => {
                    if is_newer_version(&gh.latest, &cur.latest) {
                        cur.latest = gh.latest;
                        cur.source = gh.source;
                    }
                }
                None => best = Some(gh),
            }
        }
    }

    if let (Some(ref mut info), Some(rep)) = (&mut best, repo_override) {
        info.repo = rep;
    }
    best
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TempFileGuard {
    path: PathBuf,
    disarmed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn select_writable_target_path(version: &str) -> Result<PathBuf, OicError> {
    if let Ok(exe) = env::current_exe() {
        let resolved = fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(parent) = resolved.parent() {
            if can_create_temp_in(parent) {
                return Ok(resolved);
            }
        }
    }

    if let Some(home) = dirs::home_dir() {
        #[cfg(windows)]
        let fallback_dir = home.join(".oic").join("bin");
        #[cfg(not(windows))]
        let fallback_dir = home.join(".local").join("bin");

        if fs::create_dir_all(&fallback_dir).is_ok() && can_create_temp_in(&fallback_dir) {
            #[cfg(windows)]
            return Ok(fallback_dir.join("oic.exe"));
            #[cfg(not(windows))]
            return Ok(fallback_dir.join("oic"));
        }
    }

    let tmp_dir = env::temp_dir();
    if can_create_temp_in(&tmp_dir) {
        #[cfg(windows)]
        return Ok(tmp_dir.join(format!("oic-v{version}.exe")));
        #[cfg(not(windows))]
        return Ok(tmp_dir.join(format!("oic-v{version}")));
    }

    Err(OicError::General(
        "no writable directory available for oic binary update".to_string(),
    ))
}

fn can_create_temp_in(dir: &Path) -> bool {
    let probe = dir.join(format!(".oic.writecheck.{}", process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn release_download_base_url(repo: &str, version: &str) -> String {
    if let Ok(custom) = env::var("OIC_UPDATE_BASE_URL") {
        let trimmed = custom.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let clean_repo = repo.trim().trim_matches('/');
    let clean_repo = if clean_repo.is_empty() {
        DEFAULT_GITHUB_REPO
    } else {
        clean_repo
    };
    let clean_ver = version.trim().trim_start_matches('v');
    format!("https://github.com/{clean_repo}/releases/download/v{clean_ver}")
}

fn smoke_test_binary(candidate: &Path) -> Result<(), OicError> {
    let out = Command::new(candidate)
        .arg("--version")
        .env(AUTO_UPDATED_ENV, "1")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| OicError::General(format!("failed smoke-testing downloaded oic binary: {e}")))?;
    if !out.status.success() {
        return Err(OicError::General(format!(
            "downloaded oic binary failed `--version` smoke test (exit={})",
            out.status
        )));
    }
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    if !stdout_str.trim().starts_with("oic ") {
        return Err(OicError::General(format!(
            "downloaded binary returned unexpected `--version` output: {}",
            stdout_str.trim()
        )));
    }
    Ok(())
}

fn finalize_verified_binary(tmp_path: &Path, target_path: &Path) -> Result<PathBuf, OicError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp_path, fs::Permissions::from_mode(0o755)).map_err(|e| {
            OicError::General(format!("failed setting executable permission: {e}"))
        })?;
    }

    smoke_test_binary(tmp_path)?;

    // Atomic replacement
    #[cfg(windows)]
    {
        if target_path.exists() {
            let backup = target_path.with_extension("exe.old");
            let _ = fs::remove_file(&backup);
            fs::rename(target_path, &backup).map_err(|e| {
                OicError::General(format!("failed moving running Windows binary aside: {e}"))
            })?;
        }
        fs::rename(tmp_path, target_path).map_err(|e| {
            OicError::General(format!("failed finalizing updated Windows binary: {e}"))
        })?;
    }
    #[cfg(not(windows))]
    {
        fs::rename(tmp_path, target_path).map_err(|e| {
            OicError::General(format!(
                "failed atomically replacing {}: {e}",
                target_path.display()
            ))
        })?;
    }

    Ok(target_path.to_path_buf())
}

fn make_temp_nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn download_raw_binary_with_sha256(
    client: &Client,
    asset: &str,
    bin_url: &str,
    expected_sha: &str,
    target_path: &Path,
) -> Result<PathBuf, OicError> {
    let parent_dir = target_path
        .parent()
        .ok_or_else(|| OicError::General("invalid target binary path".to_string()))?;
    let tmp_path = parent_dir.join(format!(
        ".oic.update.{}.{}.tmp",
        process::id(),
        make_temp_nonce()
    ));
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let mut bin_resp = client
        .get(bin_url)
        .send()
        .map_err(|e| OicError::Network(format!("failed downloading {bin_url}: {e}")))?;
    if !bin_resp.status().is_success() {
        return Err(OicError::Network(format!(
            "failed downloading {bin_url}: HTTP {}",
            bin_resp.status()
        )));
    }

    let mut out_file = File::create(&tmp_path).map_err(|e| {
        OicError::General(format!("cannot create temp file {}: {e}", tmp_path.display()))
    })?;
    let mut hasher = digest::Context::new(&digest::SHA256);
    let mut buf = [0u8; 32 * 1024];
    let mut total_bytes: u64 = 0;

    loop {
        let n = bin_resp
            .read(&mut buf)
            .map_err(|e| OicError::Network(format!("download read error: {e}")))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_BINARY_BYTES {
            return Err(OicError::General(
                "downloaded binary exceeds 64 MiB safety limit".to_string(),
            ));
        }
        hasher.update(&buf[..n]);
        out_file
            .write_all(&buf[..n])
            .map_err(|e| OicError::General(format!("temp write error: {e}")))?;
    }
    out_file
        .flush()
        .map_err(|e| OicError::General(format!("temp flush error: {e}")))?;
    drop(out_file);

    let actual_digest = hasher.finish();
    let mut actual_sha = String::with_capacity(64);
    for b in actual_digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut actual_sha, "{b:02x}");
    }
    if actual_sha != expected_sha {
        return Err(OicError::General(format!(
            "SHA-256 verification failed for {asset} (expected {expected_sha}, got {actual_sha})"
        )));
    }

    let installed = finalize_verified_binary(&tmp_path, target_path)?;
    guard.disarm();
    Ok(installed)
}

fn fetch_sha256_for_asset(client: &Client, sums_url: &str, asset: &str, clean_ver: &str) -> Result<String, OicError> {
    let sums_resp = client
        .get(sums_url)
        .send()
        .map_err(|e| OicError::Network(format!("failed fetching SHA256SUMS ({sums_url}): {e}")))?;
    if !sums_resp.status().is_success() {
        return Err(OicError::Network(format!(
            "failed fetching SHA256SUMS ({sums_url}): HTTP {}",
            sums_resp.status()
        )));
    }
    let sums_body = sums_resp
        .text()
        .map_err(|e| OicError::Network(format!("failed reading SHA256SUMS: {e}")))?;
    parse_sha256sums(&sums_body, asset).ok_or_else(|| {
        OicError::General(format!(
            "SHA256SUMS for v{clean_ver} does not contain an entry for '{asset}'"
        ))
    })
}

fn download_via_base_url(
    base_url: &str,
    asset: &str,
    clean_ver: &str,
    target_path: &Path,
) -> Result<PathBuf, OicError> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::General(format!("failed creating update HTTP client: {e}")))?;
    let sums_url = format!("{base_url}/SHA256SUMS");
    let asset_url = format!("{base_url}/{asset}");
    let expected_sha = fetch_sha256_for_asset(&client, &sums_url, asset, clean_ver)?;
    download_raw_binary_with_sha256(&client, asset, &asset_url, &expected_sha, target_path)
}

fn download_via_npmmirror(clean_ver: &str, target_path: &Path) -> Result<PathBuf, OicError> {
    let (npm_pkg, rel_bin) = current_platform_npm_package().ok_or_else(|| {
        OicError::General("npm CDN update is unsupported on this OS/architecture".to_string())
    })?;
    let registry = npm_registry_base();
    let meta_url = format!("{registry}/{npm_pkg}/{clean_ver}");

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::General(format!("failed creating npmmirror HTTP client: {e}")))?;

    #[derive(Deserialize)]
    struct NpmDist {
        #[serde(default)]
        tarball: String,
        #[serde(default)]
        integrity: String,
    }
    #[derive(Deserialize)]
    struct NpmPkgMeta {
        #[serde(default)]
        dist: Option<NpmDist>,
    }

    let meta_resp = client
        .get(&meta_url)
        .send()
        .map_err(|e| OicError::Network(format!("npmmirror metadata error ({meta_url}): {e}")))?;
    if !meta_resp.status().is_success() {
        return Err(OicError::Network(format!(
            "npmmirror metadata unavailable ({meta_url}): HTTP {}",
            meta_resp.status()
        )));
    }
    let meta = meta_resp
        .json::<NpmPkgMeta>()
        .map_err(|e| OicError::Network(format!("invalid npmmirror metadata JSON: {e}")))?;
    let dist = meta
        .dist
        .ok_or_else(|| OicError::General("npmmirror metadata missing dist block".to_string()))?;
    let expected_sha512 = parse_sri_sha512(&dist.integrity).ok_or_else(|| {
        OicError::General("npmmirror metadata missing valid sha512 dist.integrity".to_string())
    })?;
    let pkg_short = npm_pkg.rsplit('/').next().unwrap_or(npm_pkg);
    let tarball_url = if !dist.tarball.trim().is_empty() {
        dist.tarball.trim().to_string()
    } else {
        format!("{registry}/{npm_pkg}/-/{pkg_short}-{clean_ver}.tgz")
    };

    let parent_dir = target_path
        .parent()
        .ok_or_else(|| OicError::General("invalid target binary path".to_string()))?;
    let nonce = make_temp_nonce();
    let work_dir = parent_dir.join(format!(".oic.npm.{}.{}", process::id(), nonce));
    fs::create_dir_all(&work_dir).map_err(|e| {
        OicError::General(format!("cannot create temp work dir {}: {e}", work_dir.display()))
    })?;
    let _work_guard = TempDirGuard::new(work_dir.clone());

    let tgz_path = work_dir.join("pkg.tgz");
    let extract_dir = work_dir.join("extract");
    fs::create_dir_all(&extract_dir)
        .map_err(|e| OicError::General(format!("cannot create extract dir: {e}")))?;

    let mut tgz_resp = client
        .get(&tarball_url)
        .send()
        .map_err(|e| OicError::Network(format!("failed downloading {tarball_url}: {e}")))?;
    if !tgz_resp.status().is_success() {
        return Err(OicError::Network(format!(
            "failed downloading {tarball_url}: HTTP {}",
            tgz_resp.status()
        )));
    }

    let mut tgz_file = File::create(&tgz_path)
        .map_err(|e| OicError::General(format!("cannot create temp tarball: {e}")))?;
    let mut hasher = digest::Context::new(&digest::SHA512);
    let mut buf = [0u8; 32 * 1024];
    let mut total_bytes: u64 = 0;
    loop {
        let n = tgz_resp
            .read(&mut buf)
            .map_err(|e| OicError::Network(format!("npmmirror read error: {e}")))?;
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        if total_bytes > MAX_BINARY_BYTES {
            return Err(OicError::General(
                "downloaded tarball exceeds 64 MiB safety limit".to_string(),
            ));
        }
        hasher.update(&buf[..n]);
        tgz_file
            .write_all(&buf[..n])
            .map_err(|e| OicError::General(format!("temp tarball write error: {e}")))?;
    }
    tgz_file
        .flush()
        .map_err(|e| OicError::General(format!("temp tarball flush error: {e}")))?;
    drop(tgz_file);

    let actual_sha512 = hasher.finish();
    if actual_sha512.as_ref() != expected_sha512.as_slice() {
        return Err(OicError::General(format!(
            "SHA-512 integrity verification failed for {npm_pkg}@{clean_ver} tarball"
        )));
    }

    let tar_entry = format!("package/{rel_bin}");
    let tar_out = Command::new("tar")
        .args(["-xzf"])
        .arg(&tgz_path)
        .arg("-C")
        .arg(&extract_dir)
        .arg(&tar_entry)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| OicError::General(format!("tar extraction unavailable: {e}")))?;
    if !tar_out.status.success() {
        return Err(OicError::General(format!(
            "tar failed extracting {tar_entry} (exit={})",
            tar_out.status
        )));
    }

    let extracted_bin = extract_dir.join("package").join(rel_bin);
    if !extracted_bin.is_file() {
        return Err(OicError::General(format!(
            "extracted tarball missing expected binary {tar_entry}"
        )));
    }

    let tmp_path = parent_dir.join(format!(".oic.update.{}.{}.tmp", process::id(), nonce));
    let mut guard = TempFileGuard::new(tmp_path.clone());
    fs::rename(&extracted_bin, &tmp_path).or_else(|_| {
        fs::copy(&extracted_bin, &tmp_path).map(|_| ())
    }).map_err(|e| OicError::General(format!("failed staging extracted binary: {e}")))?;

    let installed = finalize_verified_binary(&tmp_path, target_path)?;
    guard.disarm();
    Ok(installed)
}

fn download_via_jsdelivr(
    repo: &str,
    clean_ver: &str,
    asset: &str,
    target_path: &Path,
) -> Result<PathBuf, OicError> {
    let (npm_pkg, rel_bin) = current_platform_npm_package().ok_or_else(|| {
        OicError::General("jsDelivr npm CDN update is unsupported on this OS/architecture".to_string())
    })?;
    let cdn = npm_cdn_base();
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("oic-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| OicError::General(format!("failed creating CDN HTTP client: {e}")))?;

    let cdn_sums_url = format!("{cdn}/{DEFAULT_NPM_PACKAGE}@{clean_ver}/SHA256SUMS");
    let expected_sha = fetch_sha256_for_asset(&client, &cdn_sums_url, asset, clean_ver).or_else(
        |_| {
            let gh_base = release_download_base_url(repo, clean_ver);
            let gh_sums = format!("{gh_base}/SHA256SUMS");
            fetch_sha256_for_asset(&client, &gh_sums, asset, clean_ver)
        },
    )?;

    let bin_url = format!("{cdn}/{npm_pkg}@{clean_ver}/{rel_bin}");
    download_raw_binary_with_sha256(&client, asset, &bin_url, &expected_sha, target_path)
}

/// Downloads `v<target_version>`, verifies cryptographic integrity (`SHA-512` SRI for npmmirror
/// CDN tarball or `SHA-256` against `SHA256SUMS` for jsDelivr/GitHub), smoke-tests `--version`,
/// and atomically swaps it into place. Completely stateless (cleans up all temp files on error).
pub fn download_and_install_version(
    repo: &str,
    target_version: &str,
) -> Result<PathBuf, OicError> {
    let asset = current_platform_asset_name().ok_or_else(|| {
        OicError::General("automatic binary update is unsupported on this OS/architecture".to_string())
    })?;
    let clean_ver = target_version.trim().trim_start_matches('v');
    if parse_semver_triple(clean_ver).is_none() {
        return Err(OicError::General(format!(
            "invalid target version '{target_version}'"
        )));
    }

    let target_path = select_writable_target_path(clean_ver)?;

    // Explicit custom mirror override takes full precedence.
    if let Ok(custom) = env::var("OIC_UPDATE_BASE_URL") {
        let trimmed = custom.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return download_via_base_url(trimmed, asset, clean_ver, &target_path);
        }
    }

    let source_pref = env::var(UPDATE_SOURCE_ENV)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "auto".to_string());

    let gh_base = release_download_base_url(repo, clean_ver);
    match source_pref.as_str() {
        "npmmirror" => download_via_npmmirror(clean_ver, &target_path),
        "jsdelivr" => download_via_jsdelivr(repo, clean_ver, asset, &target_path),
        "github" => download_via_base_url(&gh_base, asset, clean_ver, &target_path),
        _ => {
            let mut errors: Vec<String> = Vec::new();
            match download_via_npmmirror(clean_ver, &target_path) {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("npmmirror: {e}")),
            }
            match download_via_jsdelivr(repo, clean_ver, asset, &target_path) {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("jsDelivr: {e}")),
            }
            match download_via_base_url(&gh_base, asset, clean_ver, &target_path) {
                Ok(p) => Ok(p),
                Err(e) => {
                    errors.push(format!("GitHub: {e}"));
                    Err(OicError::Network(format!(
                        "all download channels failed for v{clean_ver} ({})",
                        errors.join("; ")
                    )))
                }
            }
        }
    }
}

/// Transparently replaces the running process with `new_binary`, preserving exact CLI arguments,
/// environment variables (including `OIC_TOKEN` / `OIC_HOST`), working directory, and `stdin`/`stdout` pipes.
pub fn reexec_current_command(new_binary: &Path) -> Result<(), OicError> {
    let orig_args: Vec<OsString> = env::args_os().skip(1).collect();
    let mut cmd = Command::new(new_binary);
    cmd.args(orig_args).env(AUTO_UPDATED_ENV, "1");

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(OicError::General(format!(
            "failed re-executing updated oic binary {}: {err}",
            new_binary.display()
        )))
    }

    #[cfg(not(unix))]
    {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| {
                OicError::General(format!(
                    "failed spawning updated oic binary {}: {e}",
                    new_binary.display()
                ))
            })?;
        process::exit(status.code().unwrap_or(1));
    }
}

/// Pre-flight stateless auto-update gate executed before task claiming, agent setup, and `oic mcp`.
/// Never prints to `stdout`. If a newer version exists, atomically installs it and transparently
/// re-executes the exact original command (never returning on success).
pub fn ensure_latest_and_reexec_if_needed(host: &str, quiet: bool) -> Result<(), OicError> {
    cleanup_windows_old_binary();

    if env_flag_truthy(AUTO_UPDATED_ENV) || env_flag_truthy(NO_AUTO_UPDATE_ENV) {
        return Ok(());
    }
    if !env_flag_truthy(FORCE_AUTO_UPDATE_ENV)
        && (cfg!(debug_assertions) || running_from_cargo_target_dir())
    {
        return Ok(());
    }

    let Some(remote) = fetch_remote_version_info(host, false) else {
        return Ok(());
    };

    let cur = current_version();
    let must_upgrade = !remote.min.is_empty() && is_newer_version(&remote.min, cur);
    if !is_newer_version(&remote.latest, cur) && !must_upgrade {
        return Ok(());
    }

    let target_ver = if is_newer_version(&remote.latest, &remote.min) || remote.min.is_empty() {
        remote.latest.as_str()
    } else {
        remote.min.as_str()
    };

    if let Some((pm, pkg)) = detect_npm_install() {
        let cmd = pm.upgrade_command(&pkg, "latest");
        let mirror_cmd = pm.mirror_upgrade_command(&pkg, "latest");
        if must_upgrade {
            return Err(OicError::General(format!(
                "server requires oic >= v{} (current v{cur}). This oic installation is managed by npm; upgrade with:\n  {cmd}\n  China mirror: {mirror_cmd}",
                remote.min
            )));
        }
        if !quiet {
            eprintln!(
                "[oic] 检测到新版本 v{target_ver}（当前 v{cur}）；当前为 npm 安装，请运行 `{cmd}` 升级（国内镜像：`{mirror_cmd}`）。"
            );
        }
        return Ok(());
    }

    if !quiet {
        eprintln!(
            "[oic] 检测到新版本 v{target_ver}（当前 v{cur}），正在无状态自动更新并校验 SHA-256..."
        );
    }

    match download_and_install_version(&remote.repo, target_ver) {
        Ok(installed_path) => {
            if !quiet {
                eprintln!(
                    "[oic] 已自动更新至 v{target_ver} ({})，正在无缝接管当前流程...",
                    installed_path.display()
                );
            }
            reexec_current_command(&installed_path)
        }
        Err(err) => {
            if must_upgrade {
                Err(OicError::General(format!(
                    "server requires oic >= v{} (current v{cur}), and auto-update failed: {err}. Run `oic update`, or install via npm: `npm i -g {DEFAULT_NPM_PACKAGE} --registry={NPM_MIRROR_REGISTRY}`.",
                    remote.min
                )))
            } else {
                if !quiet {
                    eprintln!(
                        "[oic] 自动更新至 v{target_ver} 暂不可用（{err}），本次将继续使用 v{cur}；可稍后运行 `oic update`，或使用 npm 镜像安装：`npm i -g {DEFAULT_NPM_PACKAGE} --registry={NPM_MIRROR_REGISTRY}`。"
                    );
                }
                Ok(())
            }
        }
    }
}

/// Explicit `oic update` command implementation (supports `--check`, `--force`, and `--version`).
pub fn run_explicit_update(
    host: &str,
    check_only: bool,
    force: bool,
    explicit_version: Option<&str>,
    quiet: bool,
) -> Result<UpdateOutcome, OicError> {
    cleanup_windows_old_binary();
    let cur = current_version().to_string();

    let (target_ver, repo, source) = if let Some(v) = explicit_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let clean = v.trim_start_matches('v').to_string();
        if parse_semver_triple(&clean).is_none() {
            return Err(OicError::General(format!("invalid semver version '{v}'")));
        }
        let repo = env::var("OIC_GITHUB_REPO")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string());
        (clean, repo, "explicit".to_string())
    } else {
        let info = fetch_remote_version_info(host, true).ok_or_else(|| {
            OicError::Network(
                "unable to reach OpenIC server or GitHub Releases to check latest oic version"
                    .to_string(),
            )
        })?;
        (info.latest, info.repo, info.source)
    };

    let needs_update = force || is_newer_version(&target_ver, &cur);
    if check_only || !needs_update {
        return Ok(UpdateOutcome {
            current_version: cur,
            latest_version: target_ver,
            updated: false,
            installed_path: None,
            source,
        });
    }

    if let Some((pm, pkg)) = detect_npm_install() {
        let cmd_str = pm.upgrade_command(&pkg, &target_ver);
        let mirror_cmd = pm.mirror_upgrade_command(&pkg, &target_ver);
        #[cfg(not(windows))]
        if pm == NpmPackageManager::Npm {
            if !quiet {
                eprintln!("[oic] Updating npm-managed oic via `{cmd_str}`...");
            }
            let out = Command::new("npm")
                .args(["install", "-g", &format!("{pkg}@{target_ver}")])
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    return Ok(UpdateOutcome {
                        current_version: cur,
                        latest_version: target_ver,
                        updated: true,
                        installed_path: Some(PathBuf::from("oic")),
                        source: format!("{source} (npm)"),
                    });
                }
                Ok(o) => {
                    let stderr_tail = String::from_utf8_lossy(&o.stderr)
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("npm exited with non-zero status")
                        .trim()
                        .to_string();
                    return Err(OicError::General(format!(
                        "npm upgrade failed ({stderr_tail}). Run manually:\n  {cmd_str}\n  China mirror: {mirror_cmd}"
                    )));
                }
                Err(err) => {
                    return Err(OicError::General(format!(
                        "failed invoking npm ({err}). Run manually:\n  {cmd_str}\n  China mirror: {mirror_cmd}"
                    )));
                }
            }
        }
        return Err(OicError::General(format!(
            "this oic installation is managed via npm/package manager. Upgrade with:\n  {cmd_str}\n  China mirror: {mirror_cmd}"
        )));
    }

    if !quiet {
        eprintln!("[oic] Downloading oic v{target_ver} & verifying SHA-256...");
    }
    let installed_path = download_and_install_version(&repo, &target_ver)?;
    Ok(UpdateOutcome {
        current_version: cur,
        latest_version: target_ver,
        updated: true,
        installed_path: Some(installed_path),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_versions_accurately() {
        assert!(is_newer_version("0.1.7", "0.1.6"));
        assert!(is_newer_version("v0.2.0", "0.1.9"));
        assert!(is_newer_version("1.0.0", "0.9.99"));
        assert!(!is_newer_version("0.1.6", "0.1.6"));
        assert!(!is_newer_version("0.1.5", "0.1.6"));
        assert!(is_newer_version("0.1.7-rc1", "0.1.6"));
    }

    #[test]
    fn parses_sha256sums_for_both_gnu_and_binary_marker_formats() {
        let h1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let sums = format!(
            "{h1}  oic-darwin-aarch64\n\
             {h2} *dist/oic-windows-x86_64.exe\n"
        );
        assert_eq!(parse_sha256sums(&sums, "oic-darwin-aarch64").as_deref(), Some(h1));
        assert_eq!(parse_sha256sums(&sums, "oic-windows-x86_64.exe").as_deref(), Some(h2));
        assert_eq!(parse_sha256sums(&sums, "oic-linux-x86_64-musl"), None);
    }

    #[test]
    fn extracts_release_tag_from_github_redirect_location() {
        assert_eq!(
            extract_tag_from_redirect_location("https://github.com/OpenIC-Lab/oic/releases/tag/v0.1.7"),
            Some("0.1.7".to_string())
        );
        assert_eq!(
            extract_tag_from_redirect_location("https://github.com/OpenIC-Lab/oic/releases/tag/0.2.3?foo=1"),
            Some("0.2.3".to_string())
        );
        assert_eq!(
            extract_tag_from_redirect_location("https://github.com/OpenIC-Lab/oic/releases"),
            None
        );
    }

    #[test]
    fn resolves_current_platform_release_asset_name() {
        let asset = current_platform_asset_name().expect("host platform should map to a release asset");
        assert!(asset.starts_with("oic-"));
        let (npm_pkg, rel_bin) =
            current_platform_npm_package().expect("host platform should map to an npm binary package");
        assert!(npm_pkg.starts_with("@openic/oic-"));
        assert!(rel_bin == "bin/oic" || rel_bin == "bin/oic.exe");
    }

    #[test]
    fn parses_npm_sri_sha512_integrity_hashes() {
        let valid = "sha512-JNyCenBJhNljhcK6VGnMPnrWpMBf9Y3tYQ70DW0m4iwkSrdFCnTFh+wAvE3zbCJCVWz+Ngawsj13CIggV6zToA==";
        let decoded = parse_sri_sha512(valid).expect("valid sha512 SRI should decode");
        assert_eq!(decoded.len(), 64);
        assert!(parse_sri_sha512("sha256-aaaa").is_none());
        assert!(parse_sri_sha512("sha512-not-valid-base64!!!").is_none());
    }

    #[test]
    fn detects_npm_managed_install_from_env_and_path() {
        assert_eq!(
            detect_npm_install_for(Some(Path::new("/usr/local/bin/oic")), None, None),
            None
        );
        assert_eq!(
            detect_npm_install_for(
                Some(Path::new(
                    "/usr/local/lib/node_modules/@openic/oic-darwin-arm64/bin/oic"
                )),
                None,
                None
            ),
            Some((NpmPackageManager::Npm, "@openic/oic".to_string()))
        );
        assert_eq!(
            detect_npm_install_for(
                Some(Path::new(
                    "C:\\Users\\dev\\AppData\\Roaming\\npm\\node_modules\\@openic\\oic-win32-x64\\bin\\oic.exe"
                )),
                Some("npm"),
                Some("@openic/oic")
            ),
            Some((NpmPackageManager::Npm, "@openic/oic".to_string()))
        );
        assert_eq!(
            detect_npm_install_for(
                Some(Path::new(
                    "/home/dev/.local/share/pnpm/global/5/.pnpm/@openic+oic-linux-x64-gnu@0.1.16/node_modules/@openic/oic-linux-x64-gnu/bin/oic"
                )),
                Some("npm"),
                None
            ),
            Some((NpmPackageManager::Pnpm, "@openic/oic".to_string()))
        );
        assert_eq!(
            detect_npm_install_for(
                Some(Path::new(
                    "/home/dev/.npm/_npx/1234/node_modules/@openic/oic-linux-x64-gnu/bin/oic"
                )),
                Some("npm"),
                None
            ),
            Some((NpmPackageManager::Npx, "@openic/oic".to_string()))
        );
        assert_eq!(
            NpmPackageManager::Npm.mirror_upgrade_command("@openic/oic", "latest"),
            "npm i -g @openic/oic@latest --registry=https://registry.npmmirror.com"
        );
        assert_eq!(
            NpmPackageManager::Npx.mirror_upgrade_command("@openic/oic", "latest"),
            "npx --registry=https://registry.npmmirror.com @openic/oic@latest"
        );
    }
}
