//! On-demand downloader and lifecycle state for the Tailscale Funnel plugin
//! (`tsfunnel.dll` / `libtsfunnel.so` / `libtsfunnel.dylib`).
//!
//! Instead of bundling the ~40 MB Go/tsnet shared library inside every desktop
//! installer, the binary starts with the Tailscale Funnel plugin marked as
//! uninstalled and downloads the platform-matched shared library from GitHub
//! Releases (verified against `SHA256SUMS`) when the user clicks Install.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use rhm_core::updater::{
    parse_sha256sums, verify_sha256, UpdaterConfig, CHECKSUM_ASSET_NAME, CURRENT_VERSION,
};

use crate::tailscale_ffi::{is_plugin_installed, plugin_filename, plugin_install_dir};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_PLUGIN_BYTES: u64 = 128 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: u64 = 4 * 1024 * 1024;
const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;
const USER_AGENT: &str = concat!(
    "rhm-node/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/LevRa7/remote-harness-mcp-rs)"
);

/// Serializable status snapshot of the on-demand Tailscale Funnel plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailscalePluginStatus {
    pub installed: bool,
    pub installing: bool,
    pub progress_pct: Option<u8>,
    pub asset_name: String,
    pub install_path: String,
    pub error: Option<String>,
}

struct PluginRuntimeState {
    installing: bool,
    progress_pct: Option<u8>,
    error: Option<String>,
}

type PluginListener = Arc<dyn Fn() + Send + Sync>;

/// Callback invoked when a background plugin installation finishes.
pub type PluginInstallCallback = Arc<dyn Fn(Result<PathBuf, String>) + Send + Sync>;

static PLUGIN_STATE: OnceLock<Mutex<PluginRuntimeState>> = OnceLock::new();
static PLUGIN_LISTENERS: OnceLock<Mutex<Vec<PluginListener>>> = OnceLock::new();

fn state_lock() -> &'static Mutex<PluginRuntimeState> {
    PLUGIN_STATE.get_or_init(|| {
        Mutex::new(PluginRuntimeState {
            installing: false,
            progress_pct: None,
            error: None,
        })
    })
}

fn listeners_lock() -> &'static Mutex<Vec<PluginListener>> {
    PLUGIN_LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn notify_listeners() {
    let listeners: Vec<PluginListener> = {
        let guard = listeners_lock().lock().unwrap_or_else(|p| p.into_inner());
        guard.clone()
    };
    for listener in listeners {
        listener();
    }
}

/// Register a callback fired whenever plugin installation status or progress changes.
pub fn register_plugin_listener(listener: PluginListener) {
    let mut guard = listeners_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.push(listener);
}

/// Map an OS and Rust architecture string to the GitHub Release plugin asset name.
pub fn plugin_asset_name_for(os: &str, arch: &str) -> String {
    let os = os.trim().to_ascii_lowercase();
    let arch = match arch.trim().to_ascii_lowercase().as_str() {
        "x64" | "amd64" => "x86_64".to_string(),
        "arm64" => "aarch64".to_string(),
        other => other.to_string(),
    };
    match (os.as_str(), arch.as_str()) {
        ("windows", "x86_64") => "tsfunnel-windows-x86_64.dll".to_string(),
        ("windows", "x86") => "tsfunnel-windows-x86.dll".to_string(),
        ("windows", "aarch64") => "tsfunnel-windows-aarch64.dll".to_string(),
        ("linux", "x86_64") => "tsfunnel-linux-x86_64.so".to_string(),
        ("linux", "aarch64") => "tsfunnel-linux-aarch64.so".to_string(),
        ("macos", "x86_64") => "tsfunnel-macos-x86_64.dylib".to_string(),
        ("macos", "aarch64") => "tsfunnel-macos-aarch64.dylib".to_string(),
        ("windows", other) => format!("tsfunnel-windows-{other}.dll"),
        ("macos", other) => format!("tsfunnel-macos-{other}.dylib"),
        (other_os, other_arch) => format!("tsfunnel-{other_os}-{other_arch}.so"),
    }
}

/// Release asset name for the currently running platform.
pub fn platform_plugin_asset_name() -> String {
    plugin_asset_name_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Current snapshot of Tailscale Funnel plugin installation state.
pub fn plugin_status_snapshot() -> TailscalePluginStatus {
    let install_path = plugin_install_dir().join(plugin_filename());
    let installed = is_plugin_installed();
    let guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
    TailscalePluginStatus {
        installed,
        installing: guard.installing,
        progress_pct: guard.progress_pct,
        asset_name: platform_plugin_asset_name(),
        install_path: install_path.to_string_lossy().into_owned(),
        error: guard.error.clone(),
    }
}

/// Start an asynchronous background download & SHA-256 verification of the
/// Tailscale Funnel plugin into [`plugin_install_dir()`].
pub fn start_plugin_install(on_complete: Option<PluginInstallCallback>) -> Result<(), String> {
    {
        let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
        if guard.installing {
            return Err("Tailscale Funnel plugin installation is already in progress".to_string());
        }
        guard.installing = true;
        guard.progress_pct = Some(0);
        guard.error = None;
    }
    notify_listeners();

    let spawn_res = thread::Builder::new()
        .name("rhm-tsfunnel-install".to_string())
        .spawn(move || {
            let result = install_plugin_blocking();
            {
                let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
                guard.installing = false;
                match &result {
                    Ok(_) => {
                        guard.progress_pct = Some(100);
                        guard.error = None;
                    }
                    Err(err) => {
                        guard.progress_pct = None;
                        guard.error = Some(err.clone());
                    }
                }
            }
            notify_listeners();
            if let Some(cb) = on_complete {
                cb(result);
            }
        });

    if let Err(err) = spawn_res {
        let message = format!("failed to spawn plugin installer thread: {err}");
        {
            let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
            guard.installing = false;
            guard.progress_pct = None;
            guard.error = Some(message.clone());
        }
        notify_listeners();
        return Err(message);
    }

    Ok(())
}

#[derive(Debug, Clone)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct ReleaseLookup {
    tag: String,
    asset: ReleaseAsset,
    checksum_assets: Vec<ReleaseAsset>,
}

fn http_client() -> Result<Client, String> {
    Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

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

fn fetch_release_json(
    client: &Client,
    url: &str,
    token: Option<&str>,
) -> Result<Option<Value>, String> {
    let mut request = client
        .get(url)
        .timeout(HTTP_TIMEOUT)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(tok) = token.filter(|_| is_github_api_url(url)) {
        request = request.bearer_auth(tok);
    }
    let response = request
        .send()
        .map_err(|e| format!("failed to reach GitHub Releases API: {e}"))?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(format!(
            "GitHub API rate limit reached (HTTP {status}); set MESH_UPDATE_TOKEN or retry later"
        ));
    }
    if !status.is_success() {
        return Err(format!("GitHub Releases API returned HTTP {status}"));
    }
    let text = response
        .text()
        .map_err(|e| format!("failed to read GitHub Releases response: {e}"))?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("invalid GitHub Releases JSON: {e}"))?;
    Ok(Some(value))
}

fn extract_release_assets(payload: &Value) -> (String, Vec<ReleaseAsset>) {
    let tag = payload
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .to_string();
    let assets = payload
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.trim();
                    let url = item.get("browser_download_url")?.as_str()?.trim();
                    if name.is_empty() || url.is_empty() {
                        return None;
                    }
                    Some(ReleaseAsset {
                        name: name.to_string(),
                        url: url.to_string(),
                        size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (tag, assets)
}

fn find_plugin_in_release(payload: &Value, asset_name: &str) -> Option<ReleaseLookup> {
    let (tag, assets) = extract_release_assets(payload);
    let asset = assets
        .iter()
        .find(|a| a.name == asset_name && a.size > 0)
        .cloned()?;
    let mut checksum_assets = Vec::new();
    if let Some(primary) = assets.iter().find(|a| a.name == CHECKSUM_ASSET_NAME) {
        checksum_assets.push(primary.clone());
    }
    for extra in assets
        .iter()
        .filter(|a| a.name.starts_with("SHA256SUMS-") && a.name.ends_with(".txt"))
    {
        checksum_assets.push(extra.clone());
    }
    Some(ReleaseLookup {
        tag,
        asset,
        checksum_assets,
    })
}

fn resolve_plugin_release(
    client: &Client,
    cfg: &UpdaterConfig,
    asset_name: &str,
) -> Result<ReleaseLookup, String> {
    let tag_url = format!(
        "{}/repos/{}/releases/tags/v{}",
        cfg.api_base, cfg.repo, CURRENT_VERSION
    );
    if let Some(payload) = fetch_release_json(client, &tag_url, cfg.token.as_deref())? {
        if let Some(found) = find_plugin_in_release(&payload, asset_name) {
            return Ok(found);
        }
    }

    let latest_url = format!("{}/repos/{}/releases/latest", cfg.api_base, cfg.repo);
    let Some(payload) = fetch_release_json(client, &latest_url, cfg.token.as_deref())? else {
        return Err(format!("no GitHub releases found in {}", cfg.repo));
    };
    find_plugin_in_release(&payload, asset_name).ok_or_else(|| {
        format!(
            "release asset '{asset_name}' was not found in {} (tag v{CURRENT_VERSION} or latest)",
            cfg.repo
        )
    })
}

fn download_text_limited(
    client: &Client,
    url: &str,
    token: Option<&str>,
    max_bytes: u64,
) -> Result<String, String> {
    let mut request = client
        .get(url)
        .timeout(HTTP_TIMEOUT)
        .header("Accept", "application/octet-stream");
    if let Some(tok) = token.filter(|_| is_github_api_url(url)) {
        request = request.bearer_auth(tok);
    }
    let response = request
        .send()
        .map_err(|e| format!("failed to download checksum file {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("checksum download failed with HTTP {status}"));
    }
    let mut body = Vec::new();
    response
        .take(max_bytes + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("failed to read checksum file: {e}"))?;
    if body.len() as u64 > max_bytes {
        return Err(format!("checksum file exceeds {max_bytes} bytes"));
    }
    String::from_utf8(body).map_err(|e| format!("checksum file is not UTF-8: {e}"))
}

fn download_plugin_to_temp(
    client: &Client,
    url: &str,
    token: Option<&str>,
    temp_path: &Path,
    expected_size: u64,
) -> Result<(), String> {
    let mut request = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .header("Accept", "application/octet-stream");
    if let Some(tok) = token.filter(|_| is_github_api_url(url)) {
        request = request.bearer_auth(tok);
    }
    let mut response = request
        .send()
        .map_err(|e| format!("failed to download plugin: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("plugin download failed with HTTP {status}"));
    }
    let total_bytes = response
        .content_length()
        .or_else(|| (expected_size > 0).then_some(expected_size));
    if total_bytes.is_some_and(|len| len > MAX_PLUGIN_BYTES) {
        return Err(format!(
            "plugin download exceeds maximum allowed size ({MAX_PLUGIN_BYTES} bytes)"
        ));
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .map_err(|e| format!("failed to create {}: {e}", temp_path.display()))?;

    let mut buf = vec![0u8; DOWNLOAD_CHUNK_SIZE];
    let mut downloaded: u64 = 0;
    let mut last_pct: u8 = 0;

    loop {
        let read = match response.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed while downloading plugin: {e}")),
        };
        downloaded = downloaded.saturating_add(read as u64);
        if downloaded > MAX_PLUGIN_BYTES {
            return Err(format!(
                "plugin download exceeded maximum allowed size ({MAX_PLUGIN_BYTES} bytes)"
            ));
        }
        file.write_all(&buf[..read])
            .map_err(|e| format!("failed to write {}: {e}", temp_path.display()))?;

        if let Some(total) = total_bytes.filter(|&t| t > 0) {
            let pct = ((downloaded as u128).saturating_mul(100) / (total as u128)).min(99) as u8;
            if pct != last_pct {
                last_pct = pct;
                {
                    let mut guard = state_lock().lock().unwrap_or_else(|p| p.into_inner());
                    guard.progress_pct = Some(pct);
                }
                notify_listeners();
            }
        }
    }

    file.flush()
        .map_err(|e| format!("failed to flush {}: {e}", temp_path.display()))?;
    Ok(())
}

fn install_plugin_blocking() -> Result<PathBuf, String> {
    let cfg = UpdaterConfig::from_env();
    let asset_name = platform_plugin_asset_name();
    let client = http_client()?;
    let lookup = resolve_plugin_release(&client, &cfg, &asset_name)?;

    let install_dir = plugin_install_dir();
    fs::create_dir_all(&install_dir).map_err(|e| {
        format!(
            "failed to create plugin directory {}: {e}",
            install_dir.display()
        )
    })?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp_path = install_dir.join(format!(
        ".{}.{}.{}.download",
        plugin_filename(),
        std::process::id(),
        stamp
    ));

    if let Err(err) = download_plugin_to_temp(
        &client,
        &lookup.asset.url,
        cfg.token.as_deref(),
        &temp_path,
        lookup.asset.size,
    ) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    // Find expected SHA-256 across SHA256SUMS and any per-arch SHA256SUMS-*.txt
    let mut expected_sha: Option<String> = None;
    for checksum_asset in &lookup.checksum_assets {
        if let Ok(text) = download_text_limited(
            &client,
            &checksum_asset.url,
            cfg.token.as_deref(),
            MAX_CHECKSUM_BYTES,
        ) {
            let parsed = parse_sha256sums(&text);
            if let Some(digest) = parsed.get(&asset_name) {
                expected_sha = Some(digest.clone());
                break;
            }
        }
    }

    if let Err(err) = verify_sha256(&temp_path, expected_sha.as_deref(), cfg.allow_unverified) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "plugin verification failed for {asset_name} ({}): {err}",
            lookup.tag
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!(
                "failed to set executable permissions on {}: {err}",
                temp_path.display()
            ));
        }
    }

    let final_path = install_dir.join(plugin_filename());
    #[cfg(windows)]
    {
        if final_path.exists() {
            if let Err(err) = fs::remove_file(&final_path) {
                let _ = fs::remove_file(&temp_path);
                return Err(format!(
                    "failed to replace existing plugin {}: {err}",
                    final_path.display()
                ));
            }
        }
    }
    if let Err(err) = fs::rename(&temp_path, &final_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to install plugin to {}: {err}",
            final_path.display()
        ));
    }

    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_asset_names_match_release_conventions() {
        assert_eq!(
            plugin_asset_name_for("windows", "x86_64"),
            "tsfunnel-windows-x86_64.dll"
        );
        assert_eq!(
            plugin_asset_name_for("windows", "x86"),
            "tsfunnel-windows-x86.dll"
        );
        assert_eq!(
            plugin_asset_name_for("windows", "aarch64"),
            "tsfunnel-windows-aarch64.dll"
        );
        assert_eq!(
            plugin_asset_name_for("linux", "x86_64"),
            "tsfunnel-linux-x86_64.so"
        );
        assert_eq!(
            plugin_asset_name_for("linux", "aarch64"),
            "tsfunnel-linux-aarch64.so"
        );
        assert_eq!(
            plugin_asset_name_for("macos", "x86_64"),
            "tsfunnel-macos-x86_64.dylib"
        );
        assert_eq!(
            plugin_asset_name_for("macos", "aarch64"),
            "tsfunnel-macos-aarch64.dylib"
        );
    }

    #[test]
    fn plugin_status_snapshot_populates_expected_fields() {
        let snap = plugin_status_snapshot();
        assert_eq!(snap.asset_name, platform_plugin_asset_name());
        assert!(snap.install_path.ends_with(plugin_filename()));
        assert!(!snap.installing);
    }
}
