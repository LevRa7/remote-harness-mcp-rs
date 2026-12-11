//! Single-binary self-updater exposed as the `mesh_update` MCP tool.
//!
//! The updater deliberately uses the crates already linked into `rhm-core`
//! (`reqwest` blocking with rustls, `sha2`, `serde`/`serde_json`) so a release
//! build never needs a second binary, a `curl` child process or a new dependency.
//!
//! The contract mirrors the Python node:
//!
//! * `status` never touches the network;
//! * `check` asks the GitHub Releases API and caches the answer in a state file;
//! * `apply` stages the platform asset, verifies it against the published
//!   `SHA256SUMS`, and only then swaps the running binary through a `.bak`
//!   rollback. A missing checksum entry fails closed unless the operator set
//!   `MESH_UPDATE_ALLOW_UNVERIFIED=1`; a checksum mismatch always fails.
//!
//! Configuration is read from `MESH_UPDATE_*` environment variables:
//!
//! * `MESH_UPDATE_REPO` (default `LevRa7/remote-harness-mcp-rs`)
//! * `MESH_UPDATE_CHANNEL` (`stable` or `prerelease`; `pre`, `beta`, `nightly`
//!   and `insiders` are aliases for `prerelease`)
//! * `MESH_UPDATE_CHECK`, `MESH_UPDATE_AUTO`, `MESH_UPDATE_RESTART`
//! * `MESH_UPDATE_ALLOW_UNVERIFIED`, `MESH_UPDATE_DRY_RUN`
//! * `MESH_UPDATE_TOKEN` (fallback `GITHUB_TOKEN`, then `GH_TOKEN`)
//! * `MESH_UPDATE_STATE` / `MESH_UPDATE_STATE_FILE`
//!
//! The tool never kills or re-execs the MCP process. It reports
//! `restart_pending` so the supervisor can restart the node after the JSON-RPC
//! response has been delivered.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// Version compiled into this binary.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Repository that publishes the single-binary releases.
pub const DEFAULT_REPO: &str = "LevRa7/remote-harness-mcp-rs";

/// Name of the checksum asset attached to every release.
pub const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS";

const STATE_FILE_NAME: &str = "rhm-node-update-state.json";
const API_BASE: &str = "https://api.github.com";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: u64 = 4 * 1024 * 1024;
const USER_AGENT: &str = concat!(
    "rhm-node/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/LevRa7/remote-harness-mcp-rs)"
);

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Every updater knob in one value, parsed from the process environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterConfig {
    pub repo: String,
    pub api_base: String,
    /// Normalized channel: `stable` or `prerelease`.
    pub channel: String,
    pub enabled: bool,
    pub auto: bool,
    pub restart: bool,
    pub allow_unverified: bool,
    pub dry_run: bool,
    pub token: Option<String>,
    pub state_file: PathBuf,
}

impl UpdaterConfig {
    /// Parse the configuration from the current environment.
    pub fn from_env() -> Self {
        let channel = normalize_channel(
            env_string("MESH_UPDATE_CHANNEL")
                .as_deref()
                .unwrap_or("stable"),
        );
        let token = env_string("MESH_UPDATE_TOKEN")
            .or_else(|| env_string("GITHUB_TOKEN"))
            .or_else(|| env_string("GH_TOKEN"));
        let state_file = env_string("MESH_UPDATE_STATE")
            .or_else(|| env_string("MESH_UPDATE_STATE_FILE"))
            .map(PathBuf::from)
            .unwrap_or_else(default_state_file);

        Self {
            repo: env_string("MESH_UPDATE_REPO").unwrap_or_else(|| DEFAULT_REPO.to_string()),
            api_base: env_string("MESH_UPDATE_API_BASE")
                .map(|v| v.trim_end_matches('/').to_string())
                .unwrap_or_else(|| API_BASE.to_string()),
            channel,
            enabled: env_flag("MESH_UPDATE_CHECK", true),
            auto: env_flag("MESH_UPDATE_AUTO", true),
            restart: env_flag("MESH_UPDATE_RESTART", true),
            allow_unverified: env_flag("MESH_UPDATE_ALLOW_UNVERIFIED", false),
            dry_run: env_flag("MESH_UPDATE_DRY_RUN", false),
            token,
            state_file,
        }
    }

    fn is_prerelease(&self) -> bool {
        self.channel == "prerelease"
    }
}

fn normalize_channel(raw: &str) -> String {
    let channel = raw.trim().to_ascii_lowercase();
    if matches!(
        channel.as_str(),
        "prerelease" | "pre" | "beta" | "nightly" | "insiders"
    ) {
        "prerelease".to_string()
    } else {
        "stable".to_string()
    }
}

fn env_string(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(value) => parse_env_flag(&value).unwrap_or(default),
        Err(_) => default,
    }
}

fn parse_env_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "y" => Some(true),
        "0" | "false" | "no" | "off" | "n" => Some(false),
        _ => None,
    }
}

fn default_state_file() -> PathBuf {
    if let Some(directory) = non_empty_env_os("XDG_STATE_HOME") {
        return PathBuf::from(directory)
            .join("rhm-node")
            .join(STATE_FILE_NAME);
    }
    let local_app_data = if cfg!(windows) {
        non_empty_env_os("LOCALAPPDATA")
    } else {
        None
    };
    if let Some(directory) = local_app_data {
        return PathBuf::from(directory)
            .join("rhm-node")
            .join(STATE_FILE_NAME);
    }
    if let Some(home) = non_empty_env_os("HOME").or_else(|| non_empty_env_os("USERPROFILE")) {
        return PathBuf::from(home).join(".rhm-node").join(STATE_FILE_NAME);
    }
    env::temp_dir().join(STATE_FILE_NAME)
}

fn non_empty_env_os(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

/// Tool definitions contributed to the MCP `tools/list` response.
pub fn updater_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "mesh_update",
        description: "Report updater state, check GitHub Releases, or stage, verify and \
                      atomically apply a newer single-binary release.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "check", "apply"],
                    "default": "status",
                    "description": "status (local only), check (GitHub Releases API), or apply (download, verify, swap)."
                },
                "force": {
                    "type": "boolean",
                    "default": false,
                    "description": "Apply the latest release even when it is not newer; check also proceeds when MESH_UPDATE_CHECK=0."
                },
                "offline": {
                    "type": "boolean",
                    "default": false,
                    "description": "Skip all network calls. check returns cached state; apply fails."
                },
                "restart": {
                    "type": "boolean",
                    "default": true,
                    "description": "Report that a restart is pending after apply; defaults to MESH_UPDATE_RESTART."
                }
            },
            "additionalProperties": false
        }),
    }]
}

// ---------------------------------------------------------------------------
// Action dispatch
// ---------------------------------------------------------------------------

/// Dispatch one `mesh_update` call.
///
/// `policy.read_only` is checked before any other apply work: an explicit
/// update is a mutating operation even when the checksum stage would fail.
pub fn mesh_update(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let config = UpdaterConfig::from_env();
    let action = match args.get("action") {
        None | Some(Value::Null) => "status",
        Some(Value::String(value)) => value.as_str(),
        Some(other) => {
            return Err(format!("mesh_update action must be a string, got {other}"));
        }
    };
    if action == "apply" && policy.read_only {
        return Err("mesh_update apply is blocked in read-only mode".to_string());
    }

    let force = arg_bool(args, "force", false)?;
    let offline = arg_bool(args, "offline", false)?;
    let restart = arg_bool(args, "restart", config.restart)?;

    match action {
        "status" => Ok(status_response(&config)),
        "check" => {
            if offline || (!config.enabled && !force) {
                let reason = if offline {
                    "offline requested".to_string()
                } else {
                    "update checks are disabled (MESH_UPDATE_CHECK=0); pass force=true to check \
                     anyway"
                        .to_string()
                };
                return Ok(offline_check_response(
                    &config,
                    &reason,
                    load_state(&config.state_file),
                ));
            }
            if !has_internet_connection(&config) {
                return Ok(offline_check_response(
                    &config,
                    "no internet connection",
                    load_state(&config.state_file),
                ));
            }
            let checked = perform_check(&config)?;
            let state = check_state(&checked);
            persist_state(&config.state_file, &state)?;
            Ok(check_response(&checked))
        }
        "apply" => apply_update(policy, &config, force, offline, restart),
        other => Err(format!(
            "unknown mesh_update action: {other}; expected status, check or apply"
        )),
    }
}

fn arg_bool(args: &Value, name: &str, default: bool) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(other) => Err(format!(
            "mesh_update argument '{name}' must be a boolean, got {other}"
        )),
    }
}

fn is_android_apk_mode() -> bool {
    cfg!(target_os = "android")
}

fn android_apk_status_response(config: &UpdaterConfig) -> Value {
    json!({
        "action": "status",
        "mode": "android_apk",
        "self_update_supported": false,
        "current_version": CURRENT_VERSION,
        "repo": config.repo.as_str(),
        "channel": config.channel.as_str(),
        "target_triple": current_target_triple(),
        "asset_name": Value::Null,
        "enabled": config.enabled,
        "auto": false,
        "restart": false,
        "dry_run": config.dry_run,
        "last_state": load_state(&config.state_file).unwrap_or(Value::Null),
        "note": "Android builds are distributed as an APK; binary self-update is disabled. Download and install a newer APK from GitHub Releases.",
    })
}

#[allow(dead_code)]
fn android_apk_apply_response(config: &UpdaterConfig) -> Value {
    json!({
        "action": "apply",
        "applied": false,
        "mode": "android_apk",
        "self_update_supported": false,
        "current_version": CURRENT_VERSION,
        "repo": config.repo.as_str(),
        "releases_url": format!("https://github.com/{}/releases", config.repo),
        "message": "Binary self-update is not supported for Android APK builds; download and install the latest APK from GitHub Releases.",
    })
}

fn status_response(config: &UpdaterConfig) -> Value {
    if is_android_apk_mode() {
        return android_apk_status_response(config);
    }
    json!({
        "action": "status",
        "current_version": CURRENT_VERSION,
        "repo": config.repo.as_str(),
        "channel": config.channel.as_str(),
        "target_triple": current_target_triple(),
        "asset_name": current_asset_name(),
        "current_exe": current_exe_string(),
        "enabled": config.enabled,
        "auto": config.auto,
        "restart": config.restart,
        "dry_run": config.dry_run,
        "allow_unverified": config.allow_unverified,
        "last_state": load_state(&config.state_file).unwrap_or(Value::Null),
    })
}

fn offline_check_response(
    config: &UpdaterConfig,
    reason: &str,
    last_state: Option<Value>,
) -> Value {
    if is_android_apk_mode() {
        return json!({
            "action": "check",
            "mode": "android_apk",
            "self_update_supported": false,
            "offline": true,
            "checked": false,
            "update_available": false,
            "current_version": CURRENT_VERSION,
            "repo": config.repo.as_str(),
            "channel": config.channel.as_str(),
            "asset_name": Value::Null,
            "last_state": last_state.unwrap_or(Value::Null),
            "reason": reason,
        });
    }
    json!({
        "action": "check",
        "offline": true,
        "checked": false,
        "update_available": false,
        "current_version": CURRENT_VERSION,
        "repo": config.repo.as_str(),
        "channel": config.channel.as_str(),
        "asset_name": current_asset_name(),
        "last_state": last_state.unwrap_or(Value::Null),
        "reason": reason,
    })
}

fn current_exe_string() -> String {
    match env::current_exe() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => "unknown".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Platform naming
// ---------------------------------------------------------------------------

/// Map an OS and architecture to the asset name produced by `release.yml`.
/// Map a binary prefix, OS and architecture to the release asset name.
pub fn platform_asset_name_with_prefix(prefix: &str, os: &str, arch: &str) -> String {
    let os = os.trim().to_ascii_lowercase();
    let arch = normalize_arch(arch);
    let suffix = if os == "windows" { ".exe" } else { "" };
    format!("{prefix}-{os}-{arch}{suffix}")
}

fn asset_prefix_for_exe(exe_path: &str) -> &'static str {
    let file_name = exe_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(exe_path)
        .to_ascii_lowercase();
    if file_name.contains("rhm-desktop") {
        "rhm-desktop"
    } else {
        "rhm-node"
    }
}

pub fn platform_asset_name(os: &str, arch: &str) -> String {
    let os = os.trim().to_ascii_lowercase();
    let arch = normalize_arch(arch);
    let suffix = if os == "windows" { ".exe" } else { "" };
    format!("rhm-node-{os}-{arch}{suffix}")
}

fn normalize_arch(arch: &str) -> String {
    match arch.trim().to_ascii_lowercase().as_str() {
        "x64" | "amd64" => "x86_64".to_string(),
        "arm64" => "aarch64".to_string(),
        other => other.to_string(),
    }
}

/// The Rust target triple matching the running binary.
pub fn current_target_triple() -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "x86_64-pc-windows-msvc".to_string(),
        ("windows", "aarch64") => "aarch64-pc-windows-msvc".to_string(),
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu".to_string(),
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu".to_string(),
        ("macos", "aarch64") => "aarch64-apple-darwin".to_string(),
        ("macos", "x86_64") => "x86_64-apple-darwin".to_string(),
        ("android", "aarch64") => "aarch64-linux-android".to_string(),
        ("android", "x86_64") => "x86_64-linux-android".to_string(),
        ("android", "arm") => "armv7-linux-androideabi".to_string(),
        (os, arch) => format!("{arch}-unknown-{os}"),
    }
}

/// The release asset for the running platform.
pub fn current_asset_name() -> String {
    let prefix = asset_prefix_for_exe(&current_exe_string());
    platform_asset_name_with_prefix(prefix, std::env::consts::OS, std::env::consts::ARCH)
}

// ---------------------------------------------------------------------------
// Semver
// ---------------------------------------------------------------------------

/// A parsed semantic version. Build metadata is accepted and ignored for
/// comparison; pre-release identifiers follow SemVer 2.0.0 ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    prerelease: Option<Vec<PrereleaseIdentifier>>,
}

impl Semver {
    pub fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }

    pub fn normalized(&self) -> String {
        let mut value = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if let Some(prerelease) = &self.prerelease {
            value.push('-');
            for (index, identifier) in prerelease.iter().enumerate() {
                if index != 0 {
                    value.push('.');
                }
                match identifier {
                    PrereleaseIdentifier::Numeric(number) => {
                        value.push_str(&number.to_string());
                    }
                    PrereleaseIdentifier::Alpha(text) => value.push_str(text),
                }
            }
        }
        value
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(left), Some(right)) => compare_prerelease(left, right),
            })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrereleaseIdentifier {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PrereleaseIdentifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(left), Self::Numeric(right)) => left.cmp(right),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(left), Self::Alpha(right)) => left.cmp(right),
        }
    }
}

impl PartialOrd for PrereleaseIdentifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(left: &[PrereleaseIdentifier], right: &[PrereleaseIdentifier]) -> Ordering {
    for (left_item, right_item) in left.iter().zip(right) {
        let ordering = left_item.cmp(right_item);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// Parse a version tag such as `v0.7.6`, `0.8.0-rc.2` or `1.2.3+build.5`.
pub fn parse_version(raw: &str) -> Option<Semver> {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = without_v
        .split_once('+')
        .map(|(version, _build)| version)
        .unwrap_or(without_v);
    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (without_build, None),
    };

    let mut numbers = core.split('.');
    let major = parse_numeric_part(numbers.next()?)?;
    let minor = parse_numeric_part(numbers.next().unwrap_or("0"))?;
    let patch = parse_numeric_part(numbers.next().unwrap_or("0"))?;
    if numbers.next().is_some() {
        return None;
    }

    let prerelease = match prerelease {
        None => None,
        Some(value) => {
            if value.is_empty() {
                return None;
            }
            let mut identifiers = Vec::new();
            for identifier in value.split('.') {
                if identifier.is_empty() {
                    return None;
                }
                if identifier
                    .chars()
                    .all(|character| character.is_ascii_digit())
                {
                    identifiers.push(PrereleaseIdentifier::Numeric(identifier.parse().ok()?));
                } else {
                    identifiers.push(PrereleaseIdentifier::Alpha(identifier.to_string()));
                }
            }
            Some(identifiers)
        }
    };

    Some(Semver {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn parse_numeric_part(value: &str) -> Option<u64> {
    if value.is_empty() || !value.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Compare two version-like strings. Returns `None` when either cannot be parsed.
pub fn compare_versions(left: &str, right: &str) -> Option<Ordering> {
    Some(parse_version(left)?.cmp(&parse_version(right)?))
}

/// Whether `candidate` is strictly newer than `current`.
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == Some(Ordering::Greater)
}

// ---------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------

/// Parse a GNU `SHA256SUMS` file into filename -> lowercase SHA-256.
///
/// Lines may use one or two spaces or ` *filename`, and may contain CRLF,
/// comments, blank lines and filenames with spaces. Malformed or non-SHA-256
/// lines are ignored.
pub fn parse_sha256sums(contents: &str) -> BTreeMap<String, String> {
    let mut checksums = BTreeMap::new();

    for raw_line in contents.lines() {
        let line = raw_line
            .trim_end_matches('\r')
            .trim_start_matches('\u{feff}')
            .trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(separator) = line.find(char::is_whitespace) else {
            continue;
        };
        let digest = &line[..separator];
        if digest.len() != 64
            || !digest
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            continue;
        }
        let remainder = line[separator..].trim_start();
        let filename = remainder.strip_prefix('*').unwrap_or(remainder).trim();
        if filename.is_empty() {
            continue;
        }
        checksums.insert(filename.to_string(), digest.to_ascii_lowercase());
    }

    checksums
}

/// Lowercase hex SHA-256 of an in-memory payload.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    hex_encode(digest.as_slice())
}

/// Lowercase hex SHA-256 of a file, streamed so a large binary is never loaded
/// into memory.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    Ok(hex_encode(digest.as_slice()))
}

/// Verify a file against an optional published checksum.
///
/// A published digest is always enforced, even when `allow_unverified` is true.
/// A missing digest is accepted only when `allow_unverified` is true.
pub fn verify_sha256(
    path: &Path,
    expected: Option<&str>,
    allow_unverified: bool,
) -> Result<String, String> {
    let actual = sha256_file(path)?;
    if let Some(expected) = expected {
        let expected = expected.trim().to_ascii_lowercase();
        if expected != actual {
            return Err(format!(
                "SHA-256 mismatch for {}: published {expected}, downloaded {actual}",
                path.display()
            ));
        }
    } else if !allow_unverified {
        return Err(format!(
            "no published SHA-256 for {}; refusing to install an unverified binary (set \
             MESH_UPDATE_ALLOW_UNVERIFIED=1 to override)",
            path.display()
        ));
    }
    Ok(actual)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    value
}

// ---------------------------------------------------------------------------
// Release API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct ReleaseInfo {
    tag: String,
    version: Semver,
    version_text: String,
    html_url: String,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

struct CheckResult {
    release: ReleaseInfo,
    update_available: bool,
    asset_name: String,
    asset: Option<ReleaseAsset>,
    checksum: Option<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckError {
    /// DNS, TCP, TLS, or stream error indicating missing connectivity / reachability.
    Connectivity(String),
    /// Server responded with an HTTP error, invalid JSON, or unparseable metadata.
    Api(String),
}

impl CheckError {
    fn into_message(self) -> String {
        match self {
            Self::Connectivity(msg) | Self::Api(msg) => msg,
        }
    }
}

fn perform_check(config: &UpdaterConfig) -> Result<CheckResult, String> {
    perform_check_detailed(config).map_err(CheckError::into_message)
}

fn perform_check_detailed(config: &UpdaterConfig) -> Result<CheckResult, CheckError> {
    let release = fetch_release_detailed(config)?;
    let update_available = is_newer_version(&release.version_text, CURRENT_VERSION);
    let (asset_name, asset) = if is_android_apk_mode() {
        let apk = release
            .assets
            .iter()
            .find(|asset| asset.name.to_ascii_lowercase().ends_with(".apk") && asset.size > 0)
            .cloned();
        let name = apk
            .as_ref()
            .map(|asset| asset.name.clone())
            .unwrap_or_default();
        (name, apk)
    } else {
        let name = current_asset_name();
        let matched = release
            .assets
            .iter()
            .find(|asset| asset.name == name && asset.size > 0)
            .cloned();
        (name, matched)
    };
    let checksum = release
        .assets
        .iter()
        .find(|asset| asset.name == CHECKSUM_ASSET_NAME)
        .cloned();
    Ok(CheckResult {
        release,
        update_available,
        asset_name,
        asset,
        checksum,
    })
}

fn fetch_release_detailed(config: &UpdaterConfig) -> Result<ReleaseInfo, CheckError> {
    let repo = &config.repo;
    let (url, is_list) = if config.is_prerelease() {
        (
            format!("{}/repos/{repo}/releases?per_page=20", config.api_base),
            true,
        )
    } else {
        (
            format!("{}/repos/{repo}/releases/latest", config.api_base),
            false,
        )
    };

    let client = shared_http_client().map_err(CheckError::Api)?;
    let mut request = client
        .get(&url)
        .timeout(HTTP_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(token) = config.token.as_deref().filter(|_| is_github_api_url(&url)) {
        request = request.bearer_auth(token);
    }
    let response = request.send().map_err(|error| {
        CheckError::Connectivity(format!("failed to reach the GitHub Releases API: {error}"))
    })?;
    let status = response.status();
    const MAX_GITHUB_API_BODY: usize = 2 * 1024 * 1024;
    let mut raw_body = Vec::new();
    response
        .take(MAX_GITHUB_API_BODY as u64 + 1)
        .read_to_end(&mut raw_body)
        .map_err(|error| {
            CheckError::Connectivity(format!("failed to read the GitHub response: {error}"))
        })?;
    if raw_body.len() > MAX_GITHUB_API_BODY {
        return Err(CheckError::Api(
            "GitHub Releases API response exceeded 2 MiB limit".to_string(),
        ));
    }
    let body = String::from_utf8_lossy(&raw_body).into_owned();

    if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(CheckError::Api(format!(
            "GitHub rate limit reached (HTTP {status}); set MESH_UPDATE_TOKEN to raise the \
             limit from 60 to 5000 requests per hour: {}",
            snippet(&body)
        )));
    }
    if status == StatusCode::NOT_FOUND {
        return Err(CheckError::Api(format!(
            "no releases found in {repo} (HTTP 404)"
        )));
    }
    if !status.is_success() {
        return Err(CheckError::Api(format!(
            "GitHub answered HTTP {status} for {url}: {}",
            snippet(&body)
        )));
    }

    let payload: Value = serde_json::from_str(&body)
        .map_err(|error| CheckError::Api(format!("GitHub answered with invalid JSON: {error}")))?;
    if is_list {
        let items = payload
            .as_array()
            .ok_or_else(|| CheckError::Api("the releases list was not a JSON array".to_string()))?;
        let mut newest: Option<ReleaseInfo> = None;
        for item in items {
            let Some(release) = release_from_value(item) else {
                continue;
            };
            let replace = match &newest {
                Some(current) => release.version > current.version,
                None => true,
            };
            if replace {
                newest = Some(release);
            }
        }
        newest.ok_or_else(|| {
            CheckError::Api(format!(
                "no release in {repo} carries a parseable version tag"
            ))
        })
    } else {
        release_from_value(&payload).ok_or_else(|| {
            CheckError::Api(format!(
                "release {} carries no parseable version tag",
                payload
                    .get("tag_name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>")
            ))
        })
    }
}

fn release_from_value(value: &Value) -> Option<ReleaseInfo> {
    if value.get("draft").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let tag = value
        .get("tag_name")
        .or_else(|| value.get("tag"))
        .and_then(Value::as_str)?
        .trim();
    if tag.is_empty() {
        return None;
    }
    let version = parse_version(tag)?;
    let version_text = version.normalized();
    let html_url = value
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let prerelease = value
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| version.is_prerelease());
    let assets = match value.get("assets").and_then(Value::as_array) {
        Some(items) => items.iter().filter_map(asset_from_value).collect(),
        None => Vec::new(),
    };

    Some(ReleaseInfo {
        tag: tag.to_string(),
        version,
        version_text,
        html_url,
        prerelease,
        assets,
    })
}

fn asset_from_value(value: &Value) -> Option<ReleaseAsset> {
    let name = value.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    let url = value
        .get("browser_download_url")
        .and_then(Value::as_str)?
        .trim();
    if url.is_empty() {
        return None;
    }
    Some(ReleaseAsset {
        name: name.to_string(),
        url: url.to_string(),
        size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn snippet(value: &str) -> String {
    value.trim().chars().take(200).collect()
}

fn check_response(checked: &CheckResult) -> Value {
    if is_android_apk_mode() {
        return json!({
            "action": "check",
            "mode": "android_apk",
            "self_update_supported": false,
            "offline": false,
            "checked": true,
            "update_available": checked.update_available,
            "current_version": CURRENT_VERSION,
            "latest_version": checked.release.version_text.as_str(),
            "tag": checked.release.tag.as_str(),
            "html_url": checked.release.html_url.as_str(),
            "asset_name": (!checked.asset_name.is_empty()).then_some(checked.asset_name.as_str()),
            "asset_url": checked.asset.as_ref().map(|asset| asset.url.as_str()),
            "checksum_url": checked.checksum.as_ref().map(|asset| asset.url.as_str()),
            "checksum_available": checked.checksum.is_some(),
            "prerelease": checked.release.prerelease,
            "note": "Android builds update via APK installation rather than binary self-update.",
        });
    }
    json!({
        "action": "check",
        "offline": false,
        "checked": true,
        "update_available": checked.update_available,
        "current_version": CURRENT_VERSION,
        "latest_version": checked.release.version_text.as_str(),
        "tag": checked.release.tag.as_str(),
        "html_url": checked.release.html_url.as_str(),
        "asset_name": checked.asset_name.as_str(),
        "asset_url": checked.asset.as_ref().map(|asset| asset.url.as_str()),
        "checksum_url": checked.checksum.as_ref().map(|asset| asset.url.as_str()),
        "checksum_available": checked.checksum.is_some(),
        "prerelease": checked.release.prerelease,
    })
}

fn check_state(checked: &CheckResult) -> Value {
    json!({
        "checked_at": unix_timestamp(),
        "current_version": CURRENT_VERSION,
        "latest_version": checked.release.version_text.as_str(),
        "tag": checked.release.tag.as_str(),
        "html_url": checked.release.html_url.as_str(),
        "asset_name": (!checked.asset_name.is_empty()).then_some(checked.asset_name.as_str()),
        "asset_url": checked.asset.as_ref().map(|asset| asset.url.as_str()),
        "checksum_url": checked.checksum.as_ref().map(|asset| asset.url.as_str()),
        "checksum_available": checked.checksum.is_some(),
        "prerelease": checked.release.prerelease,
        "update_available": checked.update_available,
    })
}

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

fn apply_update(
    policy: &NodePolicy,
    config: &UpdaterConfig,
    force: bool,
    offline: bool,
    restart: bool,
) -> Result<Value, String> {
    if policy.read_only {
        return Err("mesh_update apply is blocked in read-only mode".to_string());
    }
    if is_android_apk_mode() {
        return Ok(android_apk_apply_response(config));
    }
    if offline {
        return Err("cannot apply update in offline mode".to_string());
    }
    if !has_internet_connection(config) {
        return Err("cannot apply update: no internet connection".to_string());
    }

    let checked = perform_check(config)?;
    if !checked.update_available && !force {
        return Ok(json!({
            "action": "apply",
            "applied": false,
            "up_to_date": true,
            "current_version": CURRENT_VERSION,
            "latest_version": checked.release.version_text.as_str(),
        }));
    }

    let asset = checked.asset.as_ref().ok_or_else(|| {
        format!(
            "release {} does not publish asset {}",
            checked.release.tag, checked.asset_name
        )
    })?;
    let current_exe = env::current_exe()
        .map_err(|error| format!("cannot resolve the running executable: {error}"))?;
    let staging_dir = current_exe
        .parent()
        .filter(|path| path.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(env::temp_dir);
    let staged = staged_path(&staging_dir, &checked.asset_name);

    if let Err(error) = download_to_file(&asset.url, &staged, config.token.as_deref()) {
        remove_file_if_exists(&staged);
        return Err(error);
    }

    let (verified, sha256) = match verify_staged_asset(
        &checked,
        &staged,
        config.allow_unverified,
        config.token.as_deref(),
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            remove_file_if_exists(&staged);
            return Err(error);
        }
    };

    if config.dry_run {
        remove_file_if_exists(&staged);
        return Ok(json!({
            "action": "apply",
            "applied": false,
            "dry_run": true,
            "verified": verified,
            "current_version": CURRENT_VERSION,
            "target_version": checked.release.version_text.as_str(),
            "asset_name": checked.asset_name.as_str(),
            "sha256": sha256,
        }));
    }

    let swap = match swap_binary_atomic(&current_exe, &staged) {
        Ok(outcome) => outcome,
        Err(error) => {
            remove_file_if_exists(&staged);
            return Err(error);
        }
    };

    Ok(json!({
        "action": "apply",
        "applied": true,
        "previous_version": CURRENT_VERSION,
        "new_version": checked.release.version_text.as_str(),
        "backup_path": path_string(&swap.backup_path),
        "current_exe": path_string(&swap.current_exe),
        "verified": verified,
        "sha256": sha256,
        "restart_requested": restart,
        "restart_pending": restart,
        "asset_name": checked.asset_name.as_str(),
        "tag": checked.release.tag.as_str(),
    }))
}

fn verify_staged_asset(
    checked: &CheckResult,
    staged: &Path,
    allow_unverified: bool,
    token: Option<&str>,
) -> Result<(bool, String), String> {
    let checksums = if let Some(checksum) = &checked.checksum {
        Some(download_checksums(&checksum.url, token)?)
    } else {
        None
    };
    let expected = checksums
        .as_ref()
        .and_then(|sums| sums.get(&checked.asset_name).map(String::as_str));
    if expected.is_none() && !allow_unverified {
        let reason = if checked.checksum.is_some() {
            format!(
                "{} is not listed in {CHECKSUM_ASSET_NAME}",
                checked.asset_name
            )
        } else {
            format!(
                "release {} does not publish {CHECKSUM_ASSET_NAME}",
                checked.release.tag
            )
        };
        return Err(format!(
            "refusing an unverified update: {reason}; set MESH_UPDATE_ALLOW_UNVERIFIED=1 to \
             override"
        ));
    }
    let sha256 = verify_sha256(staged, expected, allow_unverified)?;
    Ok((expected.is_some(), sha256))
}

fn staged_path(directory: &Path, asset_name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let pid = std::process::id();
    directory.join(format!(".{asset_name}.{pid}.{stamp}.staged"))
}

fn remove_file_if_exists(path: &Path) {
    let _ = fs::remove_file(path);
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn shared_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .user_agent(USER_AGENT)
                .build()
                .map_err(|error| format!("failed to build the HTTP client: {error}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn download_checksums(url: &str, token: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    let body = download_limited(url, token, MAX_CHECKSUM_BYTES)?;
    let text = String::from_utf8(body)
        .map_err(|error| format!("{CHECKSUM_ASSET_NAME} was not valid UTF-8: {error}"))?;
    Ok(parse_sha256sums(&text))
}

/// Returns true only when `url` parses as `https://api.github.com` on the
/// default HTTPS port with no userinfo.
///
/// Substring checks are unsafe: `https://evil.example/api.github.com`,
/// `https://api.github.com.evil.example` and `https://api.github.com@evil.example`
/// all contain the string but are not GitHub's API host. Userinfo is rejected
/// because `url::Url::host_str` correctly returns the host after `@`, and an
/// explicit port or credentials could redirect or impersonate the request that
/// carries the bearer token.
fn is_github_api_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|parsed| {
        parsed.scheme() == "https"
            && parsed
                .host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case("api.github.com"))
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.port().is_none()
    })
}

fn download_limited(url: &str, token: Option<&str>, max_bytes: u64) -> Result<Vec<u8>, String> {
    let client = shared_http_client()?;
    let mut request = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .header("Accept", "application/octet-stream");
    if let Some(token) = token.filter(|_| is_github_api_url(url)) {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .map_err(|error| format!("download failed for {url}: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("download failed: HTTP {status} for {url}"));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(format!(
            "download from {url} exceeds {max_bytes} bytes; refusing"
        ));
    }

    let mut body = Vec::new();
    let mut limited = response.take(max_bytes + 1);
    limited
        .read_to_end(&mut body)
        .map_err(|error| format!("failed to download {url}: {error}"))?;
    if body.len() as u64 > max_bytes {
        return Err(format!(
            "download from {url} exceeds {max_bytes} bytes; refusing"
        ));
    }
    Ok(body)
}

const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;

fn calculate_progress_pct(downloaded: u64, total: Option<u64>) -> u8 {
    match total {
        Some(total) if total > 0 => {
            let pct = (downloaded as u128).saturating_mul(100) / (total as u128);
            pct.min(100) as u8
        }
        _ => 0,
    }
}

fn copy_with_progress<R, W, F>(
    reader: &mut R,
    writer: &mut W,
    total_bytes: Option<u64>,
    max_bytes: u64,
    mut on_progress: F,
) -> Result<u64, String>
where
    R: Read,
    W: Write,
    F: FnMut(u64, Option<u64>),
{
    let mut buffer = vec![0_u8; DOWNLOAD_CHUNK_SIZE];
    let mut downloaded: u64 = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.to_string()),
        };
        let next = downloaded.saturating_add(read as u64);
        if next > max_bytes {
            return Err(format!("download exceeded {max_bytes} bytes; refusing"));
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|error| error.to_string())?;
        downloaded = next;
        on_progress(downloaded, total_bytes);
    }
    Ok(downloaded)
}

fn download_to_file(url: &str, destination: &Path, token: Option<&str>) -> Result<(), String> {
    download_to_file_with_progress(url, destination, token, |_, _| {})
}

fn download_to_file_with_progress<F>(
    url: &str,
    destination: &Path,
    token: Option<&str>,
    on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, Option<u64>),
{
    let client = shared_http_client()?;
    let mut request = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .header("Accept", "application/octet-stream");
    if let Some(token) = token.filter(|_| is_github_api_url(url)) {
        request = request.bearer_auth(token);
    }
    let mut response = request
        .send()
        .map_err(|error| format!("download failed for {url}: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("download failed: HTTP {status} for {url}"));
    }
    let total_bytes = response.content_length();
    if total_bytes.is_some_and(|length| length > MAX_DOWNLOAD_BYTES) {
        return Err(format!(
            "download from {url} exceeds {MAX_DOWNLOAD_BYTES} bytes; refusing"
        ));
    }

    // `create_new` refuses to follow or reuse a pre-existing path, so a
    // planted file/symlink at the staging location can never be overwritten or
    // redirected by an attacker.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| format!("failed to create {}: {error}", destination.display()))?;
    match copy_with_progress(
        &mut response,
        &mut file,
        total_bytes,
        MAX_DOWNLOAD_BYTES,
        on_progress,
    ) {
        Ok(_) => {
            file.flush()
                .map_err(|error| format!("failed to flush {}: {error}", destination.display()))?;
            Ok(())
        }
        Err(error) => {
            drop(file);
            remove_file_if_exists(destination);
            Err(format!(
                "failed to download {url} to {}: {error}",
                destination.display()
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// State file
// ---------------------------------------------------------------------------

fn load_state(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.is_object().then_some(value)
}

fn persist_state(path: &Path, state: &Value) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create the update state directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let serialized = serde_json::to_vec_pretty(state)
        .map_err(|error| format!("failed to serialize update state: {error}"))?;
    let temporary = state_temp_path(path);
    fs::write(&temporary, serialized)
        .map_err(|error| format!("failed to write {}: {error}", temporary.display()))?;

    #[cfg(windows)]
    {
        if path.exists() {
            fs::remove_file(path)
                .map_err(|error| format!("failed to replace {}: {error}", path.display()))?;
        }
    }
    fs::rename(&temporary, path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!("failed to persist {}: {error}", path.display())
    })
}

fn state_temp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_else(|| OsString::from(STATE_FILE_NAME));
    let pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    name.push(OsString::from(format!(".{pid}.{stamp}.tmp")));
    path.with_file_name(name)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// ---------------------------------------------------------------------------
// Atomic binary swap
// ---------------------------------------------------------------------------

/// Result of a successful binary swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapOutcome {
    /// The `<current_exe>.bak` copy of the replaced binary.
    pub backup_path: PathBuf,
    /// The executable that now contains the staged release.
    pub current_exe: PathBuf,
}

/// Replace `current_exe` with `staged_new`, keeping the old binary at
/// `<current_exe>.bak`.
///
/// The swap order is important on Windows: a running `.exe` cannot be
/// overwritten, but it *can* be renamed. The current binary is therefore moved
/// aside first, the staged file is moved into its place, and any failure
/// restores the backup before returning an error.
pub fn swap_binary_atomic(current_exe: &Path, staged_new: &Path) -> Result<SwapOutcome, String> {
    if !current_exe.is_file() {
        return Err(format!(
            "current executable is missing: {}",
            current_exe.display()
        ));
    }

    let backup_path = resolve_backup_path(current_exe)?;
    fs::rename(current_exe, &backup_path).map_err(|error| {
        format!(
            "failed to move {} to {}: {error}",
            current_exe.display(),
            backup_path.display()
        )
    })?;

    if let Err(error) = install_staged(staged_new, current_exe) {
        remove_file_if_exists(staged_new);
        return match restore_backup(&backup_path, current_exe) {
            Ok(()) => Err(format!(
                "failed to install the staged update ({error}); the previous binary was restored"
            )),
            Err(rollback_error) => Err(format!(
                "failed to install the staged update ({error}); rollback also failed \
                 ({rollback_error}); the previous binary is at {}",
                backup_path.display()
            )),
        };
    }

    Ok(SwapOutcome {
        backup_path,
        current_exe: current_exe.to_path_buf(),
    })
}

fn backup_path_for(current_exe: &Path) -> PathBuf {
    let mut backup = current_exe.as_os_str().to_os_string();
    backup.push(".bak");
    PathBuf::from(backup)
}

fn fallback_backup_path_for(current_exe: &Path, pid: u32, attempt: u32) -> PathBuf {
    let mut backup = current_exe.as_os_str().to_os_string();
    if attempt == 0 {
        backup.push(format!(".bak.{pid}"));
    } else {
        backup.push(format!(".bak.{pid}.{attempt}"));
    }
    PathBuf::from(backup)
}

fn resolve_backup_path(current_exe: &Path) -> Result<PathBuf, String> {
    let primary = backup_path_for(current_exe);
    if !primary.exists() || fs::remove_file(&primary).is_ok() {
        return Ok(primary);
    }

    // On Windows an older process may still hold a lock on `<exe>.bak`.
    // Fall back to a unique `<exe>.bak.<pid>` path so the swap still succeeds.
    let pid = std::process::id();
    for attempt in 0..100_u32 {
        let candidate = fallback_backup_path_for(current_exe, pid, attempt);
        if !candidate.exists() || fs::remove_file(&candidate).is_ok() {
            return Ok(candidate);
        }
    }

    Err(format!(
        "failed to remove the stale backup {}",
        primary.display()
    ))
}

fn ensure_staged_readable(staged_new: &Path) -> Result<(), String> {
    if !staged_new.is_file() {
        return Err(format!(
            "staged update is missing or not a regular file: {}",
            staged_new.display()
        ));
    }
    let file = File::open(staged_new).map_err(|error| {
        format!(
            "staged update is missing or unreadable: {}: {error}",
            staged_new.display()
        )
    })?;
    drop(file);
    Ok(())
}

fn install_staged(staged_new: &Path, current_exe: &Path) -> Result<(), String> {
    ensure_staged_readable(staged_new)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staged_new, fs::Permissions::from_mode(0o755)).map_err(|error| {
            format!(
                "failed to make {} executable: {error}",
                staged_new.display()
            )
        })?;
    }
    move_file(staged_new, current_exe)
}

fn move_file(source: &Path, destination: &Path) -> Result<(), String> {
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            fs::copy(source, destination).map_err(|copy_error| {
                format!(
                    "could not move {} into place (rename: {rename_error}; copy: {copy_error})",
                    source.display()
                )
            })?;
            fs::remove_file(source).map_err(|remove_error| {
                format!(
                    "copied {} into place but could not remove the staged file: {remove_error}",
                    source.display()
                )
            })
        }
    }
}

fn restore_backup(backup_path: &Path, current_exe: &Path) -> Result<(), String> {
    if current_exe.exists() {
        fs::remove_file(current_exe).map_err(|error| {
            format!(
                "failed to remove the incomplete {}: {error}",
                current_exe.display()
            )
        })?;
    }
    move_file(backup_path, current_exe)
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Process-wide live update state machine
// ---------------------------------------------------------------------------

const BACKGROUND_STARTUP_DELAY: Duration = Duration::from_secs(3);
const BACKGROUND_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);
const BACKGROUND_OFFLINE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const CONNECTIVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(120);
const RESTART_FLUSH_DELAY: Duration = Duration::from_millis(350);

// ---------------------------------------------------------------------------
// Connectivity probe
// ---------------------------------------------------------------------------

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn parse_host_port(url: &str) -> Option<(String, u16)> {
    let trimmed = url.trim();
    let (default_port, rest) = if let Some(rest) = strip_ascii_prefix(trimmed, "https://") {
        (443_u16, rest)
    } else {
        let rest = strip_ascii_prefix(trimmed, "http://")?;
        (80_u16, rest)
    };

    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_user, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }

    if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (ipv6, remainder) = after_bracket.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        if remainder.is_empty() {
            return Some((ipv6.to_string(), default_port));
        }
        let port = remainder.strip_prefix(':')?.parse::<u16>().ok()?;
        return (port != 0).then(|| (ipv6.to_string(), port));
    }

    let colon_count = host_port.bytes().filter(|&b| b == b':').count();
    if colon_count > 1 {
        return None;
    }
    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        if host.is_empty() {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        (port != 0).then(|| (host.to_string(), port))
    } else {
        Some((host_port.to_string(), default_port))
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn is_bypassed_by_no_proxy(host: &str) -> bool {
    let Some(no_proxy) = env_string("NO_PROXY").or_else(|| env_string("no_proxy")) else {
        return false;
    };
    let host_lower = host.trim().to_ascii_lowercase();
    for raw_entry in no_proxy.split(',') {
        let entry = raw_entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let entry_host = entry
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(&entry)
            .trim_start_matches('.');
        if host_lower == entry_host || host_lower.ends_with(&format!(".{entry_host}")) {
            return true;
        }
    }
    false
}

fn proxy_target_for_scheme(is_https: bool) -> Option<(String, u16)> {
    let vars: &[&str] = if is_https {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for name in vars {
        if let Some(raw) = env_string(name) {
            if let Some(parsed) =
                parse_host_port(&raw).or_else(|| parse_host_port(&format!("http://{raw}")))
            {
                return Some(parsed);
            }
        }
    }
    None
}

fn connectivity_probe_target(config: &UpdaterConfig) -> Option<(String, u16)> {
    let (host, port) = parse_host_port(&config.api_base)?;
    let is_https = strip_ascii_prefix(config.api_base.trim(), "https://").is_some();
    if !is_loopback_host(&host) && !is_bypassed_by_no_proxy(&host) {
        if let Some(proxy_target) = proxy_target_for_scheme(is_https) {
            return Some(proxy_target);
        }
    }
    Some((host, port))
}

fn probe_tcp_connectivity(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if TcpStream::connect_timeout(&addr, remaining).is_ok() {
            return true;
        }
    }
    false
}

/// Check whether the updater endpoint (or configured proxy) is reachable over TCP.
///
/// Uses a fast TCP connect probe rather than an HTTP API call so offline checks
/// fail quickly and online checks never consume GitHub REST API rate-limit quota.
pub fn has_internet_connection(config: &UpdaterConfig) -> bool {
    has_internet_connection_with(config, probe_tcp_connectivity)
}

fn has_internet_connection_with<F>(config: &UpdaterConfig, probe: F) -> bool
where
    F: FnOnce(&str, u16, Duration) -> bool,
{
    let Some((host, port)) = connectivity_probe_target(config) else {
        return false;
    };
    probe(&host, port, CONNECTIVITY_PROBE_TIMEOUT)
}

/// Snapshot of the process-wide self-update state shared by Desktop and Web UIs.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct UpdateStatusSnapshot {
    pub status: String,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub tag: Option<String>,
    pub html_url: Option<String>,
    pub asset_name: String,
    pub asset_available: bool,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress_pct: u8,
    pub error: Option<String>,
}

impl Default for UpdateStatusSnapshot {
    fn default() -> Self {
        Self {
            status: "idle".to_string(),
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            tag: None,
            html_url: None,
            asset_name: current_asset_name(),
            asset_available: false,
            downloaded_bytes: 0,
            total_bytes: None,
            progress_pct: 0,
            error: None,
        }
    }
}

#[derive(Default)]
struct LiveUpdateState {
    snapshot: UpdateStatusSnapshot,
    target_exe: Option<PathBuf>,
}

type UpdateListener = Arc<dyn Fn() + Send + Sync>;
type RestartHandler = Arc<dyn Fn(PathBuf) + Send + Sync>;

static LIVE_UPDATE_STATE: OnceLock<Mutex<LiveUpdateState>> = OnceLock::new();
static UPDATE_LISTENERS: OnceLock<Mutex<Vec<UpdateListener>>> = OnceLock::new();
static RESTART_HANDLER: OnceLock<Mutex<Option<RestartHandler>>> = OnceLock::new();
static BACKGROUND_CHECKER_STARTED: AtomicBool = AtomicBool::new(false);

fn live_state() -> &'static Mutex<LiveUpdateState> {
    LIVE_UPDATE_STATE.get_or_init(|| Mutex::new(LiveUpdateState::default()))
}

fn update_listeners() -> &'static Mutex<Vec<UpdateListener>> {
    UPDATE_LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn restart_handler_slot() -> &'static Mutex<Option<RestartHandler>> {
    RESTART_HANDLER.get_or_init(|| Mutex::new(None))
}

fn notify_update_listeners() {
    let listeners = {
        let guard = update_listeners()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    };
    for listener in listeners {
        listener();
    }
}

/// Return a snapshot of the current process-wide update state.
pub fn live_update_snapshot() -> UpdateStatusSnapshot {
    live_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .snapshot
        .clone()
}

/// Register a listener invoked on update state transitions and throttled download progress.
pub fn register_update_listener(cb: Arc<dyn Fn() + Send + Sync>) {
    update_listeners()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(cb);
}

/// Register a handler invoked with the pre-swap executable path to relaunch after clean shutdown.
pub fn register_restart_handler(cb: Arc<dyn Fn(PathBuf) + Send + Sync>) {
    *restart_handler_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cb);
}

/// Start the idempotent background update checker thread (check-only, never auto-applies).
pub fn start_background_update_checker() {
    if BACKGROUND_CHECKER_STARTED
        .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
        .is_err()
    {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("rhm-update-checker".to_string())
        .spawn(|| {
            cleanup_stale_backups();
            run_background_checker_loop(
                live_state(),
                UpdaterConfig::from_env,
                has_internet_connection,
                perform_check_detailed,
                notify_update_listeners,
                BACKGROUND_STARTUP_DELAY,
                BACKGROUND_CHECK_INTERVAL,
                BACKGROUND_OFFLINE_RETRY_INTERVAL,
                std::thread::sleep,
                || true,
            );
        });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckStepOutcome {
    /// Connectivity was unavailable before or during the check; retry without showing an error banner.
    Offline,
    /// Check completed (or was skipped because a non-check state is active); wait full interval.
    CompletedOrSkipped,
}

fn can_start_background_check_in(state: &Mutex<LiveUpdateState>) -> bool {
    let guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(guard.snapshot.status.as_str(), "idle" | "error")
}

#[allow(clippy::too_many_arguments)]
fn run_background_checker_loop<CfgFn, ConnFn, CheckFn, NotifyFn, SleepFn, ContinueFn>(
    state: &Mutex<LiveUpdateState>,
    config_fn: CfgFn,
    connectivity_fn: ConnFn,
    check_fn: CheckFn,
    notify_fn: NotifyFn,
    startup_delay: Duration,
    check_interval: Duration,
    offline_retry_interval: Duration,
    mut sleep_fn: SleepFn,
    mut should_continue: ContinueFn,
) where
    CfgFn: Fn() -> UpdaterConfig,
    ConnFn: Fn(&UpdaterConfig) -> bool,
    CheckFn: Fn(&UpdaterConfig) -> Result<CheckResult, CheckError>,
    NotifyFn: Fn(),
    SleepFn: FnMut(Duration),
    ContinueFn: FnMut() -> bool,
{
    if !config_fn().enabled {
        return;
    }

    if !startup_delay.is_zero() {
        sleep_fn(startup_delay);
    }

    while should_continue() {
        let config = config_fn();
        if !config.enabled {
            sleep_fn(check_interval);
            continue;
        }

        let outcome = if can_start_background_check_in(state) {
            if !connectivity_fn(&config) {
                CheckStepOutcome::Offline
            } else {
                run_background_check_step(state, &config, &check_fn, &notify_fn)
            }
        } else {
            CheckStepOutcome::CompletedOrSkipped
        };

        if !should_continue() {
            break;
        }

        let next_sleep = match outcome {
            CheckStepOutcome::Offline => offline_retry_interval,
            CheckStepOutcome::CompletedOrSkipped => check_interval,
        };
        sleep_fn(next_sleep);
    }
}

fn run_background_check_step<CheckFn, NotifyFn>(
    state: &Mutex<LiveUpdateState>,
    config: &UpdaterConfig,
    check_fn: &CheckFn,
    notify_fn: &NotifyFn,
) -> CheckStepOutcome
where
    CheckFn: Fn(&UpdaterConfig) -> Result<CheckResult, CheckError>,
    NotifyFn: Fn(),
{
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !matches!(guard.snapshot.status.as_str(), "idle" | "error") {
            return CheckStepOutcome::CompletedOrSkipped;
        }
        guard.snapshot.status = "checking".to_string();
        guard.snapshot.error = None;
    }
    notify_fn();
    execute_check_in_state(state, config, check_fn, notify_fn)
}

/// Trigger a one-shot update check if no check or update is already active.
///
/// When online, runs the check immediately; when offline, avoids calling the API
/// and returns cleanly to `"idle"` without showing an error banner.
pub fn trigger_update_check() -> UpdateStatusSnapshot {
    let should_spawn = {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            guard.snapshot.status.as_str(),
            "checking" | "downloading" | "verifying" | "ready" | "restarting"
        ) {
            return guard.snapshot.clone();
        }
        guard.snapshot.status = "checking".to_string();
        guard.snapshot.error = None;
        true
    };

    if should_spawn {
        notify_update_listeners();
        let _ = std::thread::Builder::new()
            .name("rhm-update-check".to_string())
            .spawn(|| {
                let config = UpdaterConfig::from_env();
                execute_manual_check_in_state(
                    live_state(),
                    &config,
                    &has_internet_connection,
                    &perform_check_detailed,
                    &notify_update_listeners,
                );
            });
    }

    live_update_snapshot()
}

fn execute_manual_check_in_state<ConnFn, CheckFn, NotifyFn>(
    state: &Mutex<LiveUpdateState>,
    config: &UpdaterConfig,
    connectivity_fn: &ConnFn,
    check_fn: &CheckFn,
    notify_fn: &NotifyFn,
) -> CheckStepOutcome
where
    ConnFn: Fn(&UpdaterConfig) -> bool,
    CheckFn: Fn(&UpdaterConfig) -> Result<CheckResult, CheckError>,
    NotifyFn: Fn(),
{
    if !connectivity_fn(config) {
        let changed = {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.snapshot.status != "checking" {
                false
            } else {
                guard.snapshot.status = "idle".to_string();
                guard.snapshot.error = None;
                true
            }
        };
        if changed {
            notify_fn();
        }
        return CheckStepOutcome::Offline;
    }

    execute_check_in_state(state, config, check_fn, notify_fn)
}

fn execute_check_in_state<CheckFn, NotifyFn>(
    state: &Mutex<LiveUpdateState>,
    config: &UpdaterConfig,
    check_fn: &CheckFn,
    notify_fn: &NotifyFn,
) -> CheckStepOutcome
where
    CheckFn: Fn(&UpdaterConfig) -> Result<CheckResult, CheckError>,
    NotifyFn: Fn(),
{
    match check_fn(config) {
        Ok(checked) => {
            let _ = persist_state(&config.state_file, &check_state(&checked));
            let changed = {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.snapshot.status != "checking" {
                    false
                } else {
                    let asset_url_available =
                        checked.asset.as_ref().is_some_and(|a| !a.url.is_empty());
                    let is_available = checked.update_available && asset_url_available;
                    guard.snapshot.status =
                        if is_available { "available" } else { "idle" }.to_string();
                    guard.snapshot.current_version = CURRENT_VERSION.to_string();
                    guard.snapshot.latest_version = Some(checked.release.version_text.clone());
                    guard.snapshot.tag = Some(checked.release.tag.clone());
                    guard.snapshot.html_url = (!checked.release.html_url.is_empty())
                        .then(|| checked.release.html_url.clone());
                    if !checked.asset_name.is_empty() {
                        guard.snapshot.asset_name = checked.asset_name.clone();
                    }
                    guard.snapshot.asset_available = asset_url_available;
                    guard.snapshot.downloaded_bytes = 0;
                    guard.snapshot.total_bytes = if is_available {
                        checked.asset.as_ref().map(|a| a.size).filter(|&s| s > 0)
                    } else {
                        None
                    };
                    guard.snapshot.progress_pct = 0;
                    guard.snapshot.error = None;
                    true
                }
            };
            if changed {
                notify_fn();
            }
            CheckStepOutcome::CompletedOrSkipped
        }
        Err(CheckError::Connectivity(_)) => {
            let changed = {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.snapshot.status != "checking" {
                    false
                } else {
                    guard.snapshot.status = "idle".to_string();
                    guard.snapshot.error = None;
                    true
                }
            };
            if changed {
                notify_fn();
            }
            CheckStepOutcome::Offline
        }
        Err(CheckError::Api(error)) => {
            let changed = {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.snapshot.status != "checking" {
                    false
                } else {
                    guard.snapshot.status = "error".to_string();
                    guard.snapshot.error = Some(error);
                    true
                }
            };
            if changed {
                notify_fn();
            }
            CheckStepOutcome::CompletedOrSkipped
        }
    }
}

fn cleanup_stale_backups() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let Some(exe_name) = exe.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    cleanup_stale_backups_in_dir(dir, exe_name);
}

fn cleanup_stale_backups_in_dir(dir: &Path, exe_name: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let primary_bak = format!("{exe_name}.bak");
    let fallback_prefix = format!("{exe_name}.bak.");
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name == primary_bak || name.starts_with(&fallback_prefix) {
            let path = entry.path();
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Start a background download, checksum verification, and atomic swap of the latest release.
pub fn start_update_download(policy: &NodePolicy) -> Result<UpdateStatusSnapshot, String> {
    if policy.read_only {
        return Err("updates are blocked in read-only mode".to_string());
    }

    let snapshot = {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(
            guard.snapshot.status.as_str(),
            "downloading" | "verifying" | "ready" | "restarting"
        ) {
            return Ok(guard.snapshot.clone());
        }
        guard.snapshot.status = "downloading".to_string();
        guard.snapshot.downloaded_bytes = 0;
        guard.snapshot.progress_pct = 0;
        guard.snapshot.error = None;
        guard.snapshot.clone()
    };

    notify_update_listeners();

    let _ = std::thread::Builder::new()
        .name("rhm-update-download".to_string())
        .spawn(|| {
            if let Err(error) = run_download_verify_and_swap() {
                {
                    let mut guard = live_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.snapshot.status = "error".to_string();
                    guard.snapshot.error = Some(error);
                }
                notify_update_listeners();
            }
        });

    Ok(snapshot)
}

fn run_download_verify_and_swap() -> Result<(), String> {
    if is_android_apk_mode() {
        return Err("binary self-update is not supported for Android APK builds".to_string());
    }

    let config = UpdaterConfig::from_env();
    let checked = perform_check(&config)?;
    if !checked.update_available {
        return Err(format!(
            "no newer update is available (current version: {CURRENT_VERSION})"
        ));
    }

    let asset = checked
        .asset
        .as_ref()
        .filter(|asset| !asset.url.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "release {} does not publish asset {}",
                checked.release.tag, checked.asset_name
            )
        })?;

    {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.snapshot.latest_version = Some(checked.release.version_text.clone());
        guard.snapshot.tag = Some(checked.release.tag.clone());
        guard.snapshot.html_url =
            (!checked.release.html_url.is_empty()).then(|| checked.release.html_url.clone());
        if !checked.asset_name.is_empty() {
            guard.snapshot.asset_name = checked.asset_name.clone();
        }
        guard.snapshot.asset_available = true;
        guard.snapshot.total_bytes = (asset.size > 0).then_some(asset.size);
    }
    notify_update_listeners();

    // Capture the original executable path BEFORE renaming it aside so Windows
    // never relaunches the renamed `.bak` file.
    let target_exe = env::current_exe()
        .map_err(|error| format!("cannot resolve the running executable: {error}"))?;
    let staging_dir = target_exe
        .parent()
        .filter(|path| path.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(env::temp_dir);
    let staged = staged_path(&staging_dir, &checked.asset_name);

    let mut last_notify = Instant::now() - PROGRESS_NOTIFY_INTERVAL;
    let mut last_pct: u8 = 0;
    let asset_size = asset.size;

    if let Err(error) = download_to_file_with_progress(
        &asset.url,
        &staged,
        config.token.as_deref(),
        |downloaded, content_length| {
            let total = content_length.or_else(|| (asset_size > 0).then_some(asset_size));
            let pct = calculate_progress_pct(downloaded, total);
            let now = Instant::now();
            if pct != last_pct || now.duration_since(last_notify) >= PROGRESS_NOTIFY_INTERVAL {
                last_pct = pct;
                last_notify = now;
                {
                    let mut guard = live_state()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.snapshot.downloaded_bytes = downloaded;
                    guard.snapshot.total_bytes = total;
                    guard.snapshot.progress_pct = pct;
                }
                notify_update_listeners();
            }
        },
    ) {
        remove_file_if_exists(&staged);
        return Err(error);
    }

    {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.snapshot.status = "verifying".to_string();
        guard.snapshot.progress_pct = 100;
        if let Ok(meta) = fs::metadata(&staged) {
            guard.snapshot.downloaded_bytes = meta.len();
            if guard.snapshot.total_bytes.is_none() {
                guard.snapshot.total_bytes = Some(meta.len());
            }
        }
    }
    notify_update_listeners();

    if let Err(error) = verify_staged_asset(
        &checked,
        &staged,
        config.allow_unverified,
        config.token.as_deref(),
    ) {
        remove_file_if_exists(&staged);
        return Err(error);
    }

    if let Err(error) = swap_binary_atomic(&target_exe, &staged) {
        remove_file_if_exists(&staged);
        return Err(error);
    }

    {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.target_exe = Some(target_exe);
        guard.snapshot.status = "ready".to_string();
        guard.snapshot.progress_pct = 100;
        guard.snapshot.error = None;
    }
    notify_update_listeners();

    Ok(())
}

/// Trigger a restart into the newly swapped binary once an update is `"ready"`.
pub fn trigger_restart_to_update() -> Result<UpdateStatusSnapshot, String> {
    let (snapshot, target_exe) = {
        let mut guard = live_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.snapshot.status != "ready" {
            return Err(format!(
                "update is not ready to restart (status: {})",
                guard.snapshot.status
            ));
        }
        let target_exe = guard
            .target_exe
            .clone()
            .or_else(|| env::current_exe().ok())
            .ok_or_else(|| "cannot resolve target executable for restart".to_string())?;
        guard.snapshot.status = "restarting".to_string();
        guard.snapshot.error = None;
        (guard.snapshot.clone(), target_exe)
    };

    notify_update_listeners();

    let _ = std::thread::Builder::new()
        .name("rhm-update-restart".to_string())
        .spawn(move || {
            std::thread::sleep(RESTART_FLUSH_DELAY);
            let handler = restart_handler_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(cb) = handler {
                cb(target_exe);
            } else {
                let args: Vec<OsString> = env::args_os().skip(1).collect();
                let _ = std::process::Command::new(&target_exe).args(&args).spawn();
                std::process::exit(0);
            }
        });

    Ok(snapshot)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "rhm-updater-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create updater test directory");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn tool_schema_exposes_status_check_and_apply() {
        let tools = updater_tool_definitions();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, "mesh_update");
        let schema = &tool.input_schema;
        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["status", "check", "apply"])
        );
        assert_eq!(schema["properties"]["action"]["default"], "status");
        for name in ["force", "offline", "restart"] {
            assert_eq!(schema["properties"][name]["type"], "boolean");
        }
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn semver_comparison_follows_release_and_prerelease_rules() {
        assert!(is_newer_version("v0.2.0", "0.1.0"));
        assert_eq!(
            compare_versions("0.2.0", "0.2.0-rc.1"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("0.2.0-rc.10", "0.2.0-rc.2"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("0.2.0+build.1", "0.2.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("0.2.0-rc.1", "0.2.0"),
            Some(Ordering::Less)
        );
        assert_eq!(parse_version("v0.2.0").unwrap().normalized(), "0.2.0");
        assert!(parse_version("not-a-version").is_none());
        assert!(parse_version("1.2.3.4").is_none());
        assert!(parse_version("1.2.3-").is_none());
    }

    #[test]
    fn platform_asset_names_match_the_release_workflow() {
        assert_eq!(
            platform_asset_name("linux", "x86_64"),
            "rhm-node-linux-x86_64"
        );
        assert_eq!(
            platform_asset_name("linux", "aarch64"),
            "rhm-node-linux-aarch64"
        );
        assert_eq!(
            platform_asset_name("macos", "aarch64"),
            "rhm-node-macos-aarch64"
        );
        assert_eq!(
            platform_asset_name("macos", "x86_64"),
            "rhm-node-macos-x86_64"
        );
        assert_eq!(
            platform_asset_name("windows", "x86_64"),
            "rhm-node-windows-x86_64.exe"
        );
        assert_eq!(
            platform_asset_name("windows", "aarch64"),
            "rhm-node-windows-aarch64.exe"
        );
        assert_eq!(
            platform_asset_name("freebsd", "riscv64"),
            "rhm-node-freebsd-riscv64"
        );
        assert_eq!(
            platform_asset_name_with_prefix("rhm-desktop", "windows", "x86_64"),
            "rhm-desktop-windows-x86_64.exe"
        );
        assert_eq!(
            asset_prefix_for_exe(r"C:\Program Files\RHM\rhm-desktop.exe"),
            "rhm-desktop"
        );
        assert_eq!(
            asset_prefix_for_exe("/usr/local/bin/rhm-desktop"),
            "rhm-desktop"
        );
        assert_eq!(
            asset_prefix_for_exe(r"C:\rhm-desktop\rhm-node.exe"),
            "rhm-node"
        );
        assert_eq!(asset_prefix_for_exe("unknown"), "rhm-node");
        assert!(current_target_triple().contains('-'));
        assert!(current_asset_name().starts_with("rhm-node-"));
    }

    #[test]
    fn sha256sums_parser_accepts_gnu_formats_and_uppercase_digests() {
        let first = "A".repeat(64);
        let second = "b".repeat(64);
        let contents = format!(
            "\u{feff}# generated file\r\n\
             {first}  rhm-node-linux-x86_64\r\n\
             {second} *rhm-node-windows-x86_64.exe\r\n\
             not-a-digest  ignored.bin\r\n\
             {first}  file with spaces.tar.gz\r\n"
        );

        let parsed = parse_sha256sums(&contents);
        let first_lower = first.to_ascii_lowercase();
        let second_lower = second.to_ascii_lowercase();
        assert_eq!(parsed.get("rhm-node-linux-x86_64"), Some(&first_lower));
        assert_eq!(
            parsed.get("rhm-node-windows-x86_64.exe"),
            Some(&second_lower)
        );
        assert_eq!(parsed.get("file with spaces.tar.gz"), Some(&first_lower));
        assert!(!parsed.contains_key("ignored.bin"));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn sha256_verification_is_fail_closed() {
        let dir = TestDir::new();
        let path = dir.path.join("payload.bin");
        fs::write(&path, b"payload").expect("write payload");

        let digest = sha256_file(&path).expect("hash payload");
        assert_eq!(digest, sha256_bytes(b"payload"));
        assert_eq!(
            verify_sha256(&path, Some(digest.as_str()), false).expect("verified digest"),
            digest
        );

        let uppercase = digest.to_ascii_uppercase();
        assert_eq!(
            verify_sha256(&path, Some(uppercase.as_str()), false).expect("uppercase digest"),
            digest
        );

        let wrong = "0".repeat(64);
        assert!(verify_sha256(&path, Some(wrong.as_str()), true).is_err());
        assert!(verify_sha256(&path, None, false).is_err());
        assert_eq!(
            verify_sha256(&path, None, true).expect("allowed unverified hash"),
            digest
        );

        let sums = parse_sha256sums(&format!("{digest}  other.bin\n"));
        let missing = sums.get("payload.bin").map(String::as_str);
        assert!(verify_sha256(&path, missing, false).is_err());
        assert!(verify_sha256(&path, missing, true).is_ok());
    }

    #[test]
    fn read_only_blocks_apply_but_not_status_or_offline_check() {
        let policy = NodePolicy {
            read_only: true,
            ..NodePolicy::default()
        };

        let status = mesh_update(&policy, &json!({ "action": "status" }))
            .expect("status is safe in read-only mode");
        assert_eq!(status["action"], "status");

        let check = mesh_update(&policy, &json!({ "action": "check", "offline": true }))
            .expect("offline check is safe in read-only mode");
        assert_eq!(check["offline"], true);
        assert_eq!(check["checked"], false);

        let error = mesh_update(&policy, &json!({ "action": "apply", "offline": true }))
            .expect_err("apply must be blocked in read-only mode");
        assert!(error.contains("read-only"));
    }

    #[test]
    fn offline_check_skips_network_and_apply_refuses_offline() {
        let policy = NodePolicy::default();

        let check = mesh_update(&policy, &json!({ "action": "check", "offline": true }))
            .expect("offline check succeeds");
        assert_eq!(check["offline"], true);
        assert_eq!(check["checked"], false);
        assert_eq!(check["update_available"], false);

        let error = mesh_update(&policy, &json!({ "action": "apply", "offline": true }))
            .expect_err("offline apply must fail");
        assert_eq!(error, "cannot apply update in offline mode");
    }

    #[test]
    fn atomic_swap_backs_up_and_replaces_the_binary() {
        let dir = TestDir::new();
        let file_name = if cfg!(windows) {
            "rhm-node.exe"
        } else {
            "rhm-node"
        };
        let current = dir.path.join(file_name);
        let staged = dir.path.join(".staged-rhm-node");
        fs::write(&current, b"old-binary").expect("write old binary");
        fs::write(&staged, b"new-binary").expect("write new binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))
                .expect("set staged permissions");
        }

        let outcome = swap_binary_atomic(&current, &staged).expect("swap binary");
        assert_eq!(
            fs::read(&current).expect("read new binary"),
            b"new-binary".to_vec()
        );
        assert_eq!(
            fs::read(&outcome.backup_path).expect("read backup"),
            b"old-binary".to_vec()
        );
        assert_eq!(
            outcome.backup_path,
            dir.path.join(format!("{file_name}.bak"))
        );
        assert!(!staged.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&current)
                .expect("new binary metadata")
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0);
        }
    }

    #[test]
    fn atomic_swap_rolls_back_when_staging_is_missing() {
        let dir = TestDir::new();
        let file_name = if cfg!(windows) {
            "rhm-node.exe"
        } else {
            "rhm-node"
        };
        let current = dir.path.join(file_name);
        let staged = dir.path.join(".missing-staged");
        let backup = dir.path.join(format!("{file_name}.bak"));
        fs::write(&current, b"old-binary").expect("write old binary");

        let error =
            swap_binary_atomic(&current, &staged).expect_err("missing staged file must fail");
        assert!(error.contains("restored") || error.contains("rollback"));
        assert_eq!(
            fs::read(&current).expect("read restored binary"),
            b"old-binary".to_vec()
        );
        assert!(!backup.exists());
        assert!(!staged.exists());
    }

    #[test]
    fn update_status_snapshot_default_and_serde_roundtrip() {
        let default = UpdateStatusSnapshot::default();
        assert_eq!(default.status, "idle");
        assert_eq!(default.current_version, CURRENT_VERSION);
        assert_eq!(default.latest_version, None);
        assert_eq!(default.tag, None);
        assert_eq!(default.html_url, None);
        assert_eq!(default.asset_name, current_asset_name());
        assert!(!default.asset_available);
        assert_eq!(default.downloaded_bytes, 0);
        assert_eq!(default.total_bytes, None);
        assert_eq!(default.progress_pct, 0);
        assert_eq!(default.error, None);

        let snapshot = UpdateStatusSnapshot {
            status: "downloading".to_string(),
            current_version: "0.3.1".to_string(),
            latest_version: Some("0.4.0".to_string()),
            tag: Some("v0.4.0".to_string()),
            html_url: Some(
                "https://github.com/LevRa7/remote-harness-mcp-rs/releases/tag/v0.4.0".to_string(),
            ),
            asset_name: "rhm-node-windows-x86_64.exe".to_string(),
            asset_available: true,
            downloaded_bytes: 512,
            total_bytes: Some(1024),
            progress_pct: 50,
            error: None,
        };
        let json = serde_json::to_string(&snapshot).expect("serialize UpdateStatusSnapshot");
        let parsed: UpdateStatusSnapshot =
            serde_json::from_str(&json).expect("deserialize UpdateStatusSnapshot");
        assert_eq!(parsed, snapshot);
    }

    #[test]
    fn chunked_download_progress_calculation_and_stream_copy() {
        assert_eq!(calculate_progress_pct(0, None), 0);
        assert_eq!(calculate_progress_pct(1024, None), 0);
        assert_eq!(calculate_progress_pct(1024, Some(0)), 0);
        assert_eq!(calculate_progress_pct(0, Some(1000)), 0);
        assert_eq!(calculate_progress_pct(250, Some(1000)), 25);
        assert_eq!(calculate_progress_pct(1000, Some(1000)), 100);
        assert_eq!(calculate_progress_pct(1500, Some(1000)), 100);
        assert_eq!(calculate_progress_pct(u64::MAX / 2, Some(u64::MAX)), 49);

        // Stream larger than 64 KiB to verify multi-chunk progress callbacks.
        let payload = vec![0x5A_u8; DOWNLOAD_CHUNK_SIZE * 2 + 123];
        let total = payload.len() as u64;
        let mut reader = io::Cursor::new(&payload);
        let mut writer = Vec::new();
        let mut reports = Vec::new();

        let copied = copy_with_progress(
            &mut reader,
            &mut writer,
            Some(total),
            MAX_DOWNLOAD_BYTES,
            |downloaded, total_opt| {
                reports.push((downloaded, calculate_progress_pct(downloaded, total_opt)));
            },
        )
        .expect("chunked copy succeeds");

        assert_eq!(copied, total);
        assert_eq!(writer, payload);
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].0, DOWNLOAD_CHUNK_SIZE as u64);
        assert_eq!(reports[1].0, (DOWNLOAD_CHUNK_SIZE * 2) as u64);
        assert_eq!(reports[2], (total, 100));

        // Enforce max_bytes limit.
        let mut small_reader = io::Cursor::new(vec![1_u8; 64]);
        let mut sink = Vec::new();
        let err = copy_with_progress(&mut small_reader, &mut sink, Some(64), 32, |_, _| {})
            .expect_err("exceeding max_bytes must fail");
        assert!(err.contains("exceeded 32 bytes"));
    }

    #[test]
    fn swap_binary_atomic_falls_back_when_primary_backup_cannot_be_removed() {
        let dir = TestDir::new();
        let file_name = if cfg!(windows) {
            "rhm-node.exe"
        } else {
            "rhm-node"
        };
        let current = dir.path.join(file_name);
        let staged = dir.path.join(".staged-rhm-node");
        let primary_bak = backup_path_for(&current);
        fs::write(&current, b"old-binary").expect("write old binary");
        fs::write(&staged, b"new-binary").expect("write new binary");

        // A non-empty directory at `<exe>.bak` prevents `remove_file` on both Windows and Unix.
        fs::create_dir_all(primary_bak.join("occupied")).expect("create blocking bak dir");

        let outcome = swap_binary_atomic(&current, &staged).expect("swap with fallback bak");
        let expected_fallback = fallback_backup_path_for(&current, std::process::id(), 0);
        assert_eq!(outcome.backup_path, expected_fallback);
        assert_eq!(
            fs::read(&current).expect("read new binary"),
            b"new-binary".to_vec()
        );
        assert_eq!(
            fs::read(&outcome.backup_path).expect("read fallback backup"),
            b"old-binary".to_vec()
        );

        // Verify cleanup_stale_backups_in_dir removes both `.bak` and `.bak.<pid>`.
        let _ = fs::remove_dir_all(&primary_bak);
        fs::write(&primary_bak, b"stale").expect("write primary bak for cleanup");
        cleanup_stale_backups_in_dir(&dir.path, file_name);
        assert!(!primary_bak.exists());
        assert!(!expected_fallback.exists());
    }

    fn test_updater_config(state_dir: &TestDir, api_base: &str) -> UpdaterConfig {
        UpdaterConfig {
            repo: DEFAULT_REPO.to_string(),
            api_base: api_base.to_string(),
            channel: "stable".to_string(),
            enabled: true,
            auto: true,
            restart: true,
            allow_unverified: false,
            dry_run: false,
            token: None,
            state_file: state_dir.path.join("state.json"),
        }
    }

    fn sample_check_result(version_str: &str, update_available: bool) -> CheckResult {
        let version = parse_version(version_str).expect("valid test version");
        let asset_name = current_asset_name();
        let asset = ReleaseAsset {
            name: asset_name.clone(),
            url: format!("https://example.invalid/download/{asset_name}"),
            size: 1024,
        };
        CheckResult {
            release: ReleaseInfo {
                tag: format!("v{}", version.normalized()),
                version_text: version.normalized(),
                version,
                html_url: format!("https://example.invalid/releases/v{version_str}"),
                prerelease: false,
                assets: vec![asset.clone()],
            },
            update_available,
            asset_name,
            asset: Some(asset),
            checksum: None,
        }
    }

    #[test]
    fn background_check_interval_is_one_hour() {
        assert_eq!(BACKGROUND_CHECK_INTERVAL, Duration::from_secs(3600));
        assert!(BACKGROUND_OFFLINE_RETRY_INTERVAL > Duration::ZERO);
        assert!(BACKGROUND_OFFLINE_RETRY_INTERVAL < BACKGROUND_CHECK_INTERVAL);
    }

    #[test]
    fn parse_host_port_handles_schemes_ports_ipv6_and_invalid_urls() {
        assert_eq!(
            parse_host_port("https://api.github.com"),
            Some(("api.github.com".to_string(), 443))
        );
        assert_eq!(
            parse_host_port("http://127.0.0.1:18080/api/v3"),
            Some(("127.0.0.1".to_string(), 18080))
        );
        assert_eq!(
            parse_host_port("https://[::1]:8443/repos"),
            Some(("::1".to_string(), 8443))
        );
        assert_eq!(
            parse_host_port("https://user:pass@proxy.example.com/path"),
            Some(("proxy.example.com".to_string(), 443))
        );
        assert_eq!(parse_host_port("ftp://example.com"), None);
        assert_eq!(parse_host_port("https://"), None);
        assert_eq!(parse_host_port("https://example.com:0"), None);
        assert_eq!(parse_host_port("not-a-url"), None);
    }

    #[test]
    fn github_token_is_only_attached_for_the_exact_github_api_host() {
        for accepted in [
            "https://api.github.com/repos/LevRa7/remote-harness-mcp-rs/releases/assets/1",
            "https://API.GITHUB.COM/repos/x",
        ] {
            assert!(is_github_api_url(accepted), "rejected {accepted}");
        }

        for rejected in [
            "http://api.github.com/repos/x",
            "https://evil.example/api.github.com/asset",
            "https://evil.example/?redirect=https://api.github.com",
            "https://api.github.com.evil.example/asset",
            "https://api.github.com@evil.example/asset",
            "https://user@api.github.com/repos/x",
            "https://user:pass@api.github.com/repos/x",
            "https://api.github.com:8443/repos/x",
            "https://evil.example#api.github.com",
            "https://notapi.github.com/asset",
            "not-a-url",
            "",
        ] {
            assert!(!is_github_api_url(rejected), "accepted {rejected}");
        }
    }

    #[test]
    fn has_internet_connection_detects_reachable_and_unreachable_endpoints() {
        let dir = TestDir::new();

        let github_cfg = test_updater_config(&dir, "https://api.github.com");
        let mut probed = None;
        assert!(has_internet_connection_with(
            &github_cfg,
            |host, port, timeout| {
                probed = Some((host.to_string(), port, timeout));
                true
            }
        ));
        assert!(probed.is_some());
        let (_, port, timeout) = probed.unwrap();
        assert!(port > 0);
        assert_eq!(timeout, CONNECTIVITY_PROBE_TIMEOUT);

        let local_cfg = test_updater_config(&dir, "http://127.0.0.1:18080");
        assert!(has_internet_connection_with(&local_cfg, |host, port, _| {
            host == "127.0.0.1" && port == 18080
        }));
        assert!(!has_internet_connection_with(&local_cfg, |_, _, _| false));

        // Unreachable / invalid endpoints always return false without panicking.
        assert!(!has_internet_connection(&test_updater_config(
            &dir,
            "http://127.0.0.1:1"
        )));
        assert!(!has_internet_connection(&test_updater_config(
            &dir,
            "not-a-url"
        )));
    }

    #[test]
    fn background_checker_waits_while_offline_without_error_banner_then_checks_when_online() {
        use std::sync::atomic::AtomicUsize;

        let dir = TestDir::new();
        let state = Mutex::new(LiveUpdateState::default());
        let config = test_updater_config(&dir, "https://api.github.com");

        let probe_calls = AtomicUsize::new(0);
        let check_calls = AtomicUsize::new(0);
        let notify_calls = AtomicUsize::new(0);
        let observed_statuses = Mutex::new(Vec::<String>::new());
        let sleeps = Mutex::new(Vec::<Duration>::new());

        // Offline for the first 3 attempts (e.g., before Wi-Fi connects after login),
        // then online on attempt 4.
        run_background_checker_loop(
            &state,
            || config.clone(),
            |_| probe_calls.fetch_add(1, AtomicOrdering::SeqCst) >= 3,
            |_| {
                check_calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(sample_check_result("99.0.0", true))
            },
            || {
                notify_calls.fetch_add(1, AtomicOrdering::SeqCst);
                let snap = state.lock().unwrap().snapshot.clone();
                assert_ne!(snap.status, "error");
                assert_eq!(snap.error, None);
                observed_statuses.lock().unwrap().push(snap.status);
            },
            BACKGROUND_STARTUP_DELAY,
            BACKGROUND_CHECK_INTERVAL,
            BACKGROUND_OFFLINE_RETRY_INTERVAL,
            |duration| {
                // While offline, ensure the status stays "idle" with no error banner.
                if duration == BACKGROUND_OFFLINE_RETRY_INTERVAL {
                    let snap = state.lock().unwrap().snapshot.clone();
                    assert_eq!(snap.status, "idle");
                    assert_eq!(snap.error, None);
                    assert_eq!(check_calls.load(AtomicOrdering::SeqCst), 0);
                }
                sleeps.lock().unwrap().push(duration);
            },
            || probe_calls.load(AtomicOrdering::SeqCst) < 4,
        );

        assert_eq!(probe_calls.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(check_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(notify_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            *observed_statuses.lock().unwrap(),
            vec!["checking".to_string(), "available".to_string()]
        );

        let final_snap = state.lock().unwrap().snapshot.clone();
        assert_eq!(final_snap.status, "available");
        assert_eq!(final_snap.latest_version.as_deref(), Some("99.0.0"));
        assert_eq!(final_snap.error, None);

        assert_eq!(
            *sleeps.lock().unwrap(),
            vec![
                BACKGROUND_STARTUP_DELAY,
                BACKGROUND_OFFLINE_RETRY_INTERVAL,
                BACKGROUND_OFFLINE_RETRY_INTERVAL,
                BACKGROUND_OFFLINE_RETRY_INTERVAL,
            ]
        );
    }

    #[test]
    fn background_checker_suppresses_transient_connectivity_errors_and_schedules_retry() {
        use std::sync::atomic::AtomicUsize;

        let dir = TestDir::new();
        let state = Mutex::new(LiveUpdateState::default());
        let config = test_updater_config(&dir, "https://api.github.com");

        let check_calls = AtomicUsize::new(0);
        let sleeps = Mutex::new(Vec::<Duration>::new());

        // First check hits a transient connectivity error (e.g., Wi-Fi dropped mid-request);
        // second check succeeds and reports up-to-date, then switches to the 1-hour interval.
        run_background_checker_loop(
            &state,
            || config.clone(),
            |_| true,
            |_| {
                let attempt = check_calls.fetch_add(1, AtomicOrdering::SeqCst);
                if attempt == 0 {
                    Err(CheckError::Connectivity(
                        "failed to reach the GitHub Releases API: connection reset".to_string(),
                    ))
                } else {
                    Ok(sample_check_result(CURRENT_VERSION, false))
                }
            },
            || {
                let snap = state.lock().unwrap().snapshot.clone();
                assert_ne!(snap.status, "error");
                assert_eq!(snap.error, None);
            },
            Duration::ZERO,
            BACKGROUND_CHECK_INTERVAL,
            BACKGROUND_OFFLINE_RETRY_INTERVAL,
            |duration| {
                sleeps.lock().unwrap().push(duration);
            },
            || sleeps.lock().unwrap().len() < 2,
        );

        assert_eq!(check_calls.load(AtomicOrdering::SeqCst), 2);
        let final_snap = state.lock().unwrap().snapshot.clone();
        assert_eq!(final_snap.status, "idle");
        assert_eq!(final_snap.error, None);
        assert_eq!(
            *sleeps.lock().unwrap(),
            vec![BACKGROUND_OFFLINE_RETRY_INTERVAL, BACKGROUND_CHECK_INTERVAL]
        );
    }

    #[test]
    fn manual_check_handles_offline_gracefully_and_checks_immediately_when_online() {
        use std::sync::atomic::AtomicUsize;

        let dir = TestDir::new();
        let config = test_updater_config(&dir, "https://api.github.com");

        // 1. Offline manual check: must not call check_fn and returns cleanly to "idle".
        let offline_state = Mutex::new(LiveUpdateState {
            snapshot: UpdateStatusSnapshot {
                status: "checking".to_string(),
                ..UpdateStatusSnapshot::default()
            },
            target_exe: None,
        });
        let check_calls = AtomicUsize::new(0);
        let notifications = AtomicUsize::new(0);

        let outcome = execute_manual_check_in_state(
            &offline_state,
            &config,
            &|_| false,
            &|_| {
                check_calls.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(sample_check_result("99.0.0", true))
            },
            &|| {
                notifications.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        assert_eq!(outcome, CheckStepOutcome::Offline);
        assert_eq!(check_calls.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(notifications.load(AtomicOrdering::SeqCst), 1);
        let offline_snap = offline_state.lock().unwrap().snapshot.clone();
        assert_eq!(offline_snap.status, "idle");
        assert_eq!(offline_snap.error, None);

        // 2. Online manual check with newer release: updates to "available".
        let online_state = Mutex::new(LiveUpdateState {
            snapshot: UpdateStatusSnapshot {
                status: "checking".to_string(),
                ..UpdateStatusSnapshot::default()
            },
            target_exe: None,
        });
        let outcome = execute_manual_check_in_state(
            &online_state,
            &config,
            &|_| true,
            &|_| Ok(sample_check_result("99.0.0", true)),
            &|| {},
        );
        assert_eq!(outcome, CheckStepOutcome::CompletedOrSkipped);
        let online_snap = online_state.lock().unwrap().snapshot.clone();
        assert_eq!(online_snap.status, "available");
        assert_eq!(online_snap.latest_version.as_deref(), Some("99.0.0"));
        assert_eq!(online_snap.error, None);

        // 3. Online manual check with API error: reports "error".
        let api_err_state = Mutex::new(LiveUpdateState {
            snapshot: UpdateStatusSnapshot {
                status: "checking".to_string(),
                ..UpdateStatusSnapshot::default()
            },
            target_exe: None,
        });
        let outcome = execute_manual_check_in_state(
            &api_err_state,
            &config,
            &|_| true,
            &|_| Err(CheckError::Api("no releases found (HTTP 404)".to_string())),
            &|| {},
        );
        assert_eq!(outcome, CheckStepOutcome::CompletedOrSkipped);
        let err_snap = api_err_state.lock().unwrap().snapshot.clone();
        assert_eq!(err_snap.status, "error");
        assert_eq!(
            err_snap.error.as_deref(),
            Some("no releases found (HTTP 404)")
        );
    }
}
