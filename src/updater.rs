//! Built-in cross-platform updater backed by GitHub Releases and SHA-256 verification.
//!
//! - Windows installer (`setup-x64.exe`): downloads, verifies `SHA256SUMS.txt`, launches
//!   per-user silent Inno Setup update without UAC, and signals the app to quit cleanly.
//! - Windows portable (`portable-x64.zip`): downloads, verifies `SHA256SUMS.txt`, extracts
//!   `fifine-lite.exe`, swaps the running binary via `.old` rename, and restarts.
//! - Linux portable (`linux-x64.tar.gz`): downloads, verifies `SHA256SUMS-LINUX.txt`,
//!   extracts the executable, atomically renames over the current binary, and restarts.
//! - Linux DEB / Arch packages: never overwrites `/usr/bin/fifine-lite`; downloads and
//!   verifies the package into the user's Downloads folder and returns the exact `apt` /
//!   `pacman` command to install it.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/Holorigg/fifine-lite/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/Holorigg/fifine-lite/releases/latest";
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

const MAX_API_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 512 * 1024;
const MAX_ASSET_BYTES: u64 = 128 * 1024 * 1024;
const ALLOWED_HOSTS: [&str; 5] = [
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// Parsed `major.minor.patch` stable semantic version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    /// Parses `0.3.6` or `v0.3.6`. Pre-release suffixes (e.g. `-rc1`) are rejected on the stable channel.
    pub fn parse_stable(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().strip_prefix('v').or_else(|| raw.trim().strip_prefix('V')).unwrap_or(raw.trim());
        if trimmed.contains('-') || trimmed.contains('+') {
            return None;
        }
        let mut parts = trimmed.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor, patch })
    }

    pub fn current() -> Self {
        Self::parse_stable(env!("CARGO_PKG_VERSION")).unwrap_or(Self {
            major: 0,
            minor: 0,
            patch: 0,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Packaging flavor of the currently running FIFINE Lite executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    WindowsInstaller,
    WindowsPortable,
    LinuxPortable,
    LinuxDeb,
    LinuxArch,
    ManualOnly,
}

impl InstallMethod {
    pub fn can_self_install(self) -> bool {
        matches!(
            self,
            InstallMethod::WindowsInstaller
                | InstallMethod::WindowsPortable
                | InstallMethod::LinuxPortable
        )
    }

    pub fn checksum_asset_name(self) -> &'static str {
        match self {
            InstallMethod::WindowsInstaller | InstallMethod::WindowsPortable => "SHA256SUMS.txt",
            InstallMethod::LinuxPortable
            | InstallMethod::LinuxDeb
            | InstallMethod::LinuxArch => "SHA256SUMS-LINUX.txt",
            InstallMethod::ManualOnly => "SHA256SUMS.txt",
        }
    }

    pub fn expected_asset_name(self, version: SemVer) -> Option<String> {
        match self {
            InstallMethod::WindowsInstaller => Some(format!("FIFINE-Lite-{version}-setup-x64.exe")),
            InstallMethod::WindowsPortable => Some(format!("FIFINE-Lite-{version}-portable-x64.zip")),
            InstallMethod::LinuxPortable => Some(format!("FIFINE-Lite-{version}-linux-x64.tar.gz")),
            InstallMethod::LinuxDeb => Some(format!("FIFINE-Lite-{version}-linux-x64.deb")),
            InstallMethod::LinuxArch => Some(format!("fifine-lite-{version}-1-x86_64.pkg.tar.zst")),
            InstallMethod::ManualOnly => None,
        }
    }
}

/// Release asset metadata returned by GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

/// Information about a newer stable release available on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: SemVer,
    pub tag: String,
    pub release_url: String,
    pub notes: String,
    pub install_method: InstallMethod,
    pub asset: Option<UpdateAsset>,
    pub checksum_asset: Option<UpdateAsset>,
}

/// Result of checking GitHub Releases for a newer version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    UpToDate { etag: Option<String> },
    NotModified,
    Available { info: UpdateInfo, etag: Option<String> },
}

/// Stage of an in-progress update download/install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    DownloadingChecksum,
    DownloadingPackage,
    Verifying,
    Installing,
}

/// Progress event sent to the UI during download and installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub stage: UpdateStage,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// Outcome of applying/downloading an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Windows per-user Inno Setup installer was launched; the app should quit cleanly.
    LaunchedInstaller,
    /// Portable executable was atomically replaced and the new copy was started.
    ReplacedAndRestarted { udev_hint: bool },
    /// Verified package was saved locally for manual package-manager install (DEB/Arch or read-only dir).
    DownloadedPackage {
        saved_path: PathBuf,
        install_command: Option<String>,
    },
}

/// Current Unix timestamp in seconds.
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// True if enough time has elapsed since the previous automatic check (24 hours).
pub fn should_auto_check(last_check_epoch_secs: u64, now_secs: u64) -> bool {
    last_check_epoch_secs == 0
        || now_secs.saturating_sub(last_check_epoch_secs) >= AUTO_CHECK_INTERVAL_SECS
}

/// Validates that a URL uses HTTPS and points exclusively to an allowed GitHub host.
pub fn is_allowed_download_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    if host_port.is_empty() || host_port.contains('@') {
        return false;
    }
    let host = host_port.split(':').next().unwrap_or("");
    ALLOWED_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

/// Parses a GNU/PowerShell `SHA256SUMS*.txt` file and returns the lowercase 64-hex SHA-256
/// digest matching `asset_name` (tolerates leading `*` or `./` prefixes).
pub fn parse_sha256sums(content: &str, asset_name: &str) -> Option<String> {
    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let file = rest
            .trim_start_matches('*')
            .trim_start_matches("./")
            .trim_start_matches(".\\");
        if file == asset_name {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Computes lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Verifies `bytes` against an expected 64-character hex SHA-256 digest.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    expected_hex.len() == 64 && sha256_hex(bytes).eq_ignore_ascii_case(expected_hex)
}

/// Cleans up a leftover `.old` executable after a Windows portable self-update.
pub fn cleanup_old_executable() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let old = old_exe_path(&exe);
        if old.exists() {
            let _ = fs::remove_file(old);
        }
    }
}

#[cfg(windows)]
fn old_exe_path(exe: &Path) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

/// Detects how the currently running FIFINE Lite binary was installed.
pub fn detect_install_method() -> InstallMethod {
    if std::env::consts::ARCH != "x86_64" {
        return InstallMethod::ManualOnly;
    }
    #[cfg(windows)]
    {
        if is_windows_inno_install() {
            InstallMethod::WindowsInstaller
        } else {
            InstallMethod::WindowsPortable
        }
    }
    #[cfg(target_os = "linux")]
    {
        use crate::diagnostics::LinuxInstallKind;
        use crate::diagnostics::linux::{
            PACKAGE_UDEV_RULE_NAME, detect_install_kind, parse_os_release,
        };
        let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let distro = parse_os_release(&os_release);
        let exe_in_usr_bin = std::env::current_exe()
            .ok()
            .is_some_and(|p| p.starts_with("/usr/bin") || p.starts_with("/usr/local/bin"));
        let pkg_rule = Path::new("/usr/lib/udev/rules.d")
            .join(PACKAGE_UDEV_RULE_NAME)
            .exists();
        match detect_install_kind(&distro, exe_in_usr_bin, pkg_rule) {
            LinuxInstallKind::ArchPackage => InstallMethod::LinuxArch,
            LinuxInstallKind::DebPackage => InstallMethod::LinuxDeb,
            LinuxInstallKind::Portable => InstallMethod::LinuxPortable,
            LinuxInstallKind::Unknown => InstallMethod::ManualOnly,
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        InstallMethod::ManualOnly
    }
}

#[cfg(windows)]
fn is_windows_inno_install() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    if dir.join("unins000.exe").exists() {
        return true;
    }
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;
    let key_path = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{6E1B2C3A-9F4D-4B7E-A1C8-3D5F7A2E9B41}_is1";
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(key_path) else {
        return false;
    };
    let Ok(location) = key.get_value::<String, _>("InstallLocation") else {
        return false;
    };
    let loc_path = PathBuf::from(location.trim_end_matches('\\'));
    loc_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&dir.to_string_lossy())
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

fn build_agent() -> ureq::Agent {
    static CRYPTO_INIT: Once = Once::new();
    CRYPTO_INIT.call_once(|| {
        // Use ring intentionally so Windows/Linux builds never require CMake/NASM (aws-lc-sys).
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .max_redirects(0)
        .http_status_as_error(false)
        .user_agent(format!("FIFINE-Lite/{}", env!("CARGO_PKG_VERSION")))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Performs an HTTPS GET while validating every redirect target against [`is_allowed_download_url`].
fn get_with_allowed_redirects(
    agent: &ureq::Agent,
    initial_url: &str,
    headers: &[(&str, &str)],
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut url = initial_url.to_owned();
    for hop in 0..=5 {
        if !is_allowed_download_url(&url) {
            return Err("Blocked redirect to an untrusted host.".to_owned());
        }
        let mut req = agent.get(&url);
        if hop == 0 {
            for &(name, value) in headers {
                req = req.header(name, value);
            }
        }
        let resp = req
            .call()
            .map_err(|_| "Could not reach GitHub.".to_owned())?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err("GitHub returned an empty redirect.".to_owned());
            };
            url = location.to_owned();
            continue;
        }
        return Ok(resp);
    }
    Err("Too many redirects while contacting GitHub.".to_owned())
}

/// Parses a GitHub Releases `/latest` JSON payload into a [`CheckOutcome`].
pub fn parse_release_json(
    json: &str,
    current_version: SemVer,
    install_method: InstallMethod,
    etag: Option<String>,
) -> Result<CheckOutcome, String> {
    let release: GithubRelease =
        serde_json::from_str(json).map_err(|_| "Invalid release metadata from GitHub.".to_owned())?;
    if release.draft || release.prerelease {
        return Ok(CheckOutcome::UpToDate { etag });
    }
    let Some(latest) = SemVer::parse_stable(&release.tag_name) else {
        return Ok(CheckOutcome::UpToDate { etag });
    };
    if latest <= current_version {
        return Ok(CheckOutcome::UpToDate { etag });
    }
    let release_url = if is_allowed_download_url(&release.html_url) {
        release.html_url
    } else {
        RELEASES_PAGE_URL.to_owned()
    };

    let expected_name = install_method.expected_asset_name(latest);
    let asset = expected_name.and_then(|expected| {
        release.assets.iter().find_map(|a| {
            (a.name == expected && is_allowed_download_url(&a.browser_download_url)).then(|| {
                UpdateAsset {
                    name: a.name.clone(),
                    download_url: a.browser_download_url.clone(),
                    size: a.size,
                }
            })
        })
    });

    let checksum_name = install_method.checksum_asset_name();
    let checksum_asset = release.assets.iter().find_map(|a| {
        (a.name == checksum_name && is_allowed_download_url(&a.browser_download_url)).then(|| {
            UpdateAsset {
                name: a.name.clone(),
                download_url: a.browser_download_url.clone(),
                size: a.size,
            }
        })
    });

    let notes = sanitize_release_notes(&release.body);
    Ok(CheckOutcome::Available {
        info: UpdateInfo {
            version: latest,
            tag: release.tag_name,
            release_url,
            notes,
            install_method,
            asset,
            checksum_asset,
        },
        etag,
    })
}

fn sanitize_release_notes(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() >= 2000 {
            out.push_str("...");
            break;
        }
        if ch == '\r' {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Checks GitHub Releases for a newer stable version.
pub fn check_for_updates(cached_etag: Option<&str>) -> Result<CheckOutcome, String> {
    if !is_allowed_download_url(RELEASES_API_URL) {
        return Err("Update URL is not allowed.".to_owned());
    }
    let agent = build_agent();
    let mut headers = vec![
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    if let Some(etag) = cached_etag.filter(|s| !s.trim().is_empty()) {
        headers.push(("If-None-Match", etag));
    }
    let mut resp = get_with_allowed_redirects(&agent, RELEASES_API_URL, &headers)
        .map_err(|_| "Could not reach GitHub to check for updates.".to_owned())?;
    let status = resp.status().as_u16();
    if status == 304 {
        return Ok(CheckOutcome::NotModified);
    }
    if status == 403 || status == 429 {
        return Err("GitHub API rate limit reached. Try again later.".to_owned());
    }
    if status != 200 {
        return Err(format!("GitHub returned HTTP {status}."));
    }
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_API_BYTES as u64)
        .read_to_string()
        .map_err(|_| "Could not read GitHub release response.".to_owned())?;

    parse_release_json(&body, SemVer::current(), detect_install_method(), etag)
}

/// Downloads, SHA-256 verifies, and applies (or saves for DEB/Arch) the update.
pub fn download_and_install(
    info: &UpdateInfo,
    mut on_progress: impl FnMut(DownloadProgress),
) -> Result<InstallOutcome, String> {
    let asset = info
        .asset
        .as_ref()
        .ok_or_else(|| "No matching release file was found for this platform.".to_owned())?;
    let checksum_asset = info
        .checksum_asset
        .as_ref()
        .ok_or_else(|| "Release checksum file is missing; refusing unverified update.".to_owned())?;

    if !is_allowed_download_url(&asset.download_url)
        || !is_allowed_download_url(&checksum_asset.download_url)
    {
        return Err("Blocked download from an untrusted host.".to_owned());
    }

    let agent = build_agent();

    // 1. Download checksum manifest first.
    on_progress(DownloadProgress {
        stage: UpdateStage::DownloadingChecksum,
        downloaded_bytes: 0,
        total_bytes: (checksum_asset.size > 0).then_some(checksum_asset.size),
    });
    let checksum_text = download_small_text(&agent, &checksum_asset.download_url, MAX_CHECKSUM_BYTES)?;
    let expected_sha = parse_sha256sums(&checksum_text, &asset.name).ok_or_else(|| {
        format!(
            "Checksum for {} was not found in {}.",
            asset.name, checksum_asset.name
        )
    })?;

    // 2. Stream download the release asset while hashing on the fly.
    let total_hint = (asset.size > 0).then_some(asset.size);
    on_progress(DownloadProgress {
        stage: UpdateStage::DownloadingPackage,
        downloaded_bytes: 0,
        total_bytes: total_hint,
    });
    let payload = download_bytes_with_progress(&agent, &asset.download_url, total_hint, &mut on_progress)?;

    // 3. Verify SHA-256 strictly before extracting or launching anything.
    on_progress(DownloadProgress {
        stage: UpdateStage::Verifying,
        downloaded_bytes: payload.len() as u64,
        total_bytes: Some(payload.len() as u64),
    });
    if !verify_sha256(&payload, &expected_sha) {
        return Err("SHA-256 verification failed. The downloaded file was discarded.".to_owned());
    }

    // 4. Apply according to the platform's install method.
    on_progress(DownloadProgress {
        stage: UpdateStage::Installing,
        downloaded_bytes: payload.len() as u64,
        total_bytes: Some(payload.len() as u64),
    });
    apply_verified_payload(info.install_method, &asset.name, &payload)
}

fn download_small_text(agent: &ureq::Agent, url: &str, max_bytes: usize) -> Result<String, String> {
    let mut resp = get_with_allowed_redirects(agent, url, &[])
        .map_err(|_| "Could not download release checksums.".to_owned())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("Checksum download failed with HTTP {status}."));
    }
    resp.body_mut()
        .with_config()
        .limit(max_bytes as u64)
        .read_to_string()
        .map_err(|_| "Could not read checksum file.".to_owned())
}

fn download_bytes_with_progress(
    agent: &ureq::Agent,
    url: &str,
    total_hint: Option<u64>,
    on_progress: &mut impl FnMut(DownloadProgress),
) -> Result<Vec<u8>, String> {
    let resp = get_with_allowed_redirects(agent, url, &[])
        .map_err(|_| "Could not download the update package.".to_owned())?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("Update download failed with HTTP {status}."));
    }
    let content_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .or(total_hint);
    if let Some(len) = content_len {
        if len > MAX_ASSET_BYTES {
            return Err("Update file exceeds the maximum allowed size.".to_owned());
        }
    }

    let mut reader = resp.into_body().into_reader();
    let mut out = Vec::with_capacity(content_len.unwrap_or(0).min(32 * 1024 * 1024) as usize);
    let mut chunk = [0u8; 32 * 1024];
    let mut last_reported = 0u64;
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|_| "Connection interrupted while downloading update.".to_owned())?;
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > MAX_ASSET_BYTES {
            return Err("Update file exceeds the maximum allowed size.".to_owned());
        }
        out.extend_from_slice(&chunk[..n]);
        let downloaded = out.len() as u64;
        if downloaded.saturating_sub(last_reported) >= 128 * 1024 {
            last_reported = downloaded;
            on_progress(DownloadProgress {
                stage: UpdateStage::DownloadingPackage,
                downloaded_bytes: downloaded,
                total_bytes: content_len,
            });
        }
    }
    on_progress(DownloadProgress {
        stage: UpdateStage::DownloadingPackage,
        downloaded_bytes: out.len() as u64,
        total_bytes: content_len.or(Some(out.len() as u64)),
    });
    Ok(out)
}

fn apply_verified_payload(
    method: InstallMethod,
    asset_name: &str,
    payload: &[u8],
) -> Result<InstallOutcome, String> {
    match method {
        #[cfg(windows)]
        InstallMethod::WindowsInstaller => install_windows_setup(asset_name, payload),
        #[cfg(windows)]
        InstallMethod::WindowsPortable => install_windows_portable(asset_name, payload),
        #[cfg(target_os = "linux")]
        InstallMethod::LinuxPortable => install_linux_portable(asset_name, payload),
        InstallMethod::LinuxDeb => save_package_for_manager(asset_name, payload, "sudo apt install"),
        InstallMethod::LinuxArch => save_package_for_manager(asset_name, payload, "sudo pacman -U"),
        _ => save_package_for_manager(asset_name, payload, ""),
    }
}

#[cfg(windows)]
fn install_windows_setup(asset_name: &str, payload: &[u8]) -> Result<InstallOutcome, String> {
    let dir = std::env::temp_dir().join("fifine-lite-update");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let installer_path = dir.join(asset_name);
    write_file_synced(&installer_path, payload)?;
    Command::new(&installer_path)
        .args(["/SP-", "/SILENT", "/CLOSEAPPLICATIONS", "/NORESTART"])
        .spawn()
        .map_err(|e| format!("Could not launch the installer: {e}"))?;
    Ok(InstallOutcome::LaunchedInstaller)
}

#[cfg(windows)]
fn install_windows_portable(asset_name: &str, payload: &[u8]) -> Result<InstallOutcome, String> {
    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_dir = current_exe
        .parent()
        .ok_or("Could not determine the application folder.")?;
    let new_exe_bytes = extract_windows_exe_from_zip(payload)?;

    let staged_new = exe_dir.join(format!("fifine-lite.{}.new.exe", std::process::id()));
    if write_file_synced(&staged_new, &new_exe_bytes).is_err() {
        // Folder is likely read-only; fall back cleanly to saving the verified zip in Downloads.
        return save_package_for_manager(asset_name, payload, "");
    }

    let old_path = old_exe_path(&current_exe);
    let _ = fs::remove_file(&old_path);
    if let Err(err) = fs::rename(&current_exe, &old_path) {
        let _ = fs::remove_file(&staged_new);
        return Err(format!("Could not prepare executable swap: {err}"));
    }
    if let Err(err) = fs::rename(&staged_new, &current_exe) {
        let _ = fs::rename(&old_path, &current_exe);
        let _ = fs::remove_file(&staged_new);
        return Err(format!("Could not replace executable: {err}"));
    }
    if let Err(err) = Command::new(&current_exe).spawn() {
        let _ = fs::remove_file(&current_exe);
        let _ = fs::rename(&old_path, &current_exe);
        return Err(format!("Could not start updated executable: {err}"));
    }
    Ok(InstallOutcome::ReplacedAndRestarted { udev_hint: false })
}

#[cfg(windows)]
fn extract_windows_exe_from_zip(zip_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|_| "Downloaded portable archive is invalid.".to_owned())?;
    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|_| "Could not read entry from portable archive.".to_owned())?;
        let name = entry.name().replace('\\', "/");
        if name.eq_ignore_ascii_case("fifine-lite.exe") || name.to_ascii_lowercase().ends_with("/fifine-lite.exe") {
            let mut buf = Vec::with_capacity(entry.size().min(MAX_ASSET_BYTES) as usize);
            entry
                .read_to_end(&mut buf)
                .map_err(|_| "Could not extract fifine-lite.exe from archive.".to_owned())?;
            return Ok(buf);
        }
    }
    Err("fifine-lite.exe was not found inside the downloaded archive.".to_owned())
}

#[cfg(target_os = "linux")]
fn install_linux_portable(asset_name: &str, payload: &[u8]) -> Result<InstallOutcome, String> {
    use std::os::unix::fs::PermissionsExt;

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_dir = current_exe
        .parent()
        .ok_or("Could not determine the application folder.")?;
    let (new_bin, bundled_rules) = extract_linux_portable_from_tar_gz(payload)?;

    let staged_new = exe_dir.join(format!(".fifine-lite.{}.new", std::process::id()));
    if write_file_synced(&staged_new, &new_bin).is_err() {
        return save_package_for_manager(asset_name, payload, "");
    }
    if let Err(err) = fs::set_permissions(&staged_new, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&staged_new);
        return Err(format!("Could not mark updated binary executable: {err}"));
    }
    if let Err(err) = fs::rename(&staged_new, &current_exe) {
        let _ = fs::remove_file(&staged_new);
        return Err(format!("Could not replace Linux executable: {err}"));
    }

    let udev_hint = bundled_rules.is_some_and(|rules| {
        let installed = fs::read_to_string("/etc/udev/rules.d/70-fifine-lite.rules")
            .or_else(|_| fs::read_to_string("/usr/lib/udev/rules.d/70-fifine-lite.rules"))
            .ok();
        installed.as_deref().map(str::trim) != Some(rules.trim())
    });

    Command::new(&current_exe)
        .spawn()
        .map_err(|e| format!("Updated binary installed, but restart failed: {e}"))?;
    Ok(InstallOutcome::ReplacedAndRestarted { udev_hint })
}

#[cfg(target_os = "linux")]
fn extract_linux_portable_from_tar_gz(tar_gz_bytes: &[u8]) -> Result<(Vec<u8>, Option<String>), String> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(tar_gz_bytes));
    let mut archive = tar::Archive::new(decoder);
    let mut binary = None;
    let mut rules = None;
    let entries = archive
        .entries()
        .map_err(|_| "Downloaded tar.gz archive is invalid.".to_owned())?;
    for entry in entries {
        let mut entry = entry.map_err(|_| "Could not read tar.gz entry.".to_owned())?;
        let is_file = entry.header().entry_type().is_file();
        let (is_bin, is_rules) = {
            let path = entry
                .path()
                .map_err(|_| "Invalid path in tar.gz archive.".to_owned())?;
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            (file_name == "fifine-lite", file_name == "70-fifine-lite.rules")
        };
        if is_file && is_bin {
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|_| "Could not extract fifine-lite binary.".to_owned())?;
            binary = Some(buf);
        } else if is_file && is_rules {
            let mut text = String::new();
            if entry.read_to_string(&mut text).is_ok() {
                rules = Some(text);
            }
        }
    }
    let binary = binary.ok_or("fifine-lite binary was not found inside the downloaded tar.gz.")?;
    Ok((binary, rules))
}

fn save_package_for_manager(
    asset_name: &str,
    payload: &[u8],
    cmd_prefix: &str,
) -> Result<InstallOutcome, String> {
    let downloads = user_downloads_dir();
    fs::create_dir_all(&downloads).map_err(|e| e.to_string())?;
    let dest = downloads.join(asset_name);
    write_file_synced(&dest, payload)?;
    let install_command = (!cmd_prefix.is_empty()).then(|| format!("{cmd_prefix} \"{}\"", dest.display()));
    Ok(InstallOutcome::DownloadedPackage {
        saved_path: dest,
        install_command,
    })
}

fn user_downloads_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(profile).join("Downloads");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR") {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                return path;
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Downloads");
        }
    }
    std::env::temp_dir().join("fifine-lite-updates")
}

fn write_file_synced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parses_stable_tags_and_rejects_prereleases() {
        let v35 = SemVer::parse_stable("0.3.5").unwrap();
        let v36 = SemVer::parse_stable("v0.3.6").unwrap();
        let v40 = SemVer::parse_stable("V0.4.0").unwrap();
        assert!(v35 < v36);
        assert!(v36 < v40);
        assert_eq!(v36.to_string(), "0.3.6");
        assert_eq!(SemVer::parse_stable("v0.3.7-rc1"), None);
        assert_eq!(SemVer::parse_stable("0.3"), None);
    }

    #[test]
    fn domain_allowlist_blocks_untrusted_and_non_https_urls() {
        assert!(is_allowed_download_url(RELEASES_API_URL));
        assert!(is_allowed_download_url(
            "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.6/FIFINE-Lite-0.3.6-setup-x64.exe"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(!is_allowed_download_url("http://github.com/Holorigg/fifine-lite"));
        assert!(!is_allowed_download_url("https://evil.example.com/fifine.exe"));
        assert!(!is_allowed_download_url("https://github.com@evil.example.com/a"));
    }

    #[test]
    fn parses_windows_and_linux_arch_sha256sums_and_rejects_mismatch() {
        let sample_bytes = b"fifine-lite-release-payload";
        let expected = sha256_hex(sample_bytes);
        let sums = format!(
            "\u{feff}{expected}  FIFINE-Lite-0.3.6-setup-x64.exe\n\
             {expected}  ./fifine-lite-0.3.6-1-x86_64.pkg.tar.zst\n\
             0000000000000000000000000000000000000000000000000000000000000000 *other.zip\n"
        );
        assert_eq!(
            parse_sha256sums(&sums, "FIFINE-Lite-0.3.6-setup-x64.exe").as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            parse_sha256sums(&sums, "fifine-lite-0.3.6-1-x86_64.pkg.tar.zst").as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(parse_sha256sums(&sums, "missing.deb"), None);
        assert!(verify_sha256(sample_bytes, &expected));
        assert!(!verify_sha256(b"tampered", &expected));
    }

    #[test]
    fn parses_github_release_and_selects_matching_asset_for_each_platform() {
        let json = r#"{
            "tag_name": "v0.3.7",
            "html_url": "https://github.com/Holorigg/fifine-lite/releases/tag/v0.3.7",
            "draft": false,
            "prerelease": false,
            "body": "Built-in diagnostics and updater.",
            "assets": [
                { "name": "FIFINE-Lite-0.3.7-setup-x64.exe", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/FIFINE-Lite-0.3.7-setup-x64.exe", "size": 1000 },
                { "name": "FIFINE-Lite-0.3.7-portable-x64.zip", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/FIFINE-Lite-0.3.7-portable-x64.zip", "size": 900 },
                { "name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/SHA256SUMS.txt", "size": 200 },
                { "name": "FIFINE-Lite-0.3.7-linux-x64.tar.gz", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/FIFINE-Lite-0.3.7-linux-x64.tar.gz", "size": 950 },
                { "name": "FIFINE-Lite-0.3.7-linux-x64.deb", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/FIFINE-Lite-0.3.7-linux-x64.deb", "size": 960 },
                { "name": "fifine-lite-0.3.7-1-x86_64.pkg.tar.zst", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/fifine-lite-0.3.7-1-x86_64.pkg.tar.zst", "size": 970 },
                { "name": "SHA256SUMS-LINUX.txt", "browser_download_url": "https://github.com/Holorigg/fifine-lite/releases/download/v0.3.7/SHA256SUMS-LINUX.txt", "size": 210 }
            ]
        }"#;
        let current = SemVer::parse_stable("0.3.6").unwrap();

        for (method, expected_asset, expected_sum) in [
            (InstallMethod::WindowsInstaller, "FIFINE-Lite-0.3.7-setup-x64.exe", "SHA256SUMS.txt"),
            (InstallMethod::WindowsPortable, "FIFINE-Lite-0.3.7-portable-x64.zip", "SHA256SUMS.txt"),
            (InstallMethod::LinuxPortable, "FIFINE-Lite-0.3.7-linux-x64.tar.gz", "SHA256SUMS-LINUX.txt"),
            (InstallMethod::LinuxDeb, "FIFINE-Lite-0.3.7-linux-x64.deb", "SHA256SUMS-LINUX.txt"),
            (InstallMethod::LinuxArch, "fifine-lite-0.3.7-1-x86_64.pkg.tar.zst", "SHA256SUMS-LINUX.txt"),
        ] {
            let outcome = parse_release_json(json, current, method, Some("W/\"1\"".into())).unwrap();
            let CheckOutcome::Available { info, .. } = outcome else {
                panic!("expected Available for {method:?}");
            };
            assert_eq!(info.version, SemVer { major: 0, minor: 3, patch: 7 });
            assert_eq!(info.asset.as_ref().unwrap().name, expected_asset);
            assert_eq!(info.checksum_asset.as_ref().unwrap().name, expected_sum);
        }

        // Same version returns UpToDate.
        let same = parse_release_json(
            json,
            SemVer::parse_stable("0.3.7").unwrap(),
            InstallMethod::WindowsInstaller,
            None,
        )
        .unwrap();
        assert!(matches!(same, CheckOutcome::UpToDate { .. }));
    }

    #[test]
    fn auto_check_throttle_waits_24_hours() {
        assert!(should_auto_check(0, 1000));
        assert!(!should_auto_check(1000, 1000 + AUTO_CHECK_INTERVAL_SECS - 1));
        assert!(should_auto_check(1000, 1000 + AUTO_CHECK_INTERVAL_SECS));
    }
}
