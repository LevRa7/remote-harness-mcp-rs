//! Persistent desktop configuration stored in `%APPDATA%\RemoteHarnessMCP\config.json`
//! (or `~/.config/RemoteHarnessMCP/config.json` on non-Windows platforms).

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How the local MCP server is exposed to remote clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TunnelMode {
    /// In-process Tailscale Funnel (`tsnet`).
    #[default]
    TailscaleFunnel,
    /// In-process Cloudflare Quick Tunnel (QUIC, no binary).
    Cloudflare,
    /// Bind on `127.0.0.1` only without an external tunnel.
    Localhost,
}

impl TunnelMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::TailscaleFunnel => "Tailscale Funnel",
            Self::Cloudflare => "Cloudflare Tunnel",
            Self::Localhost => "Localhost only",
        }
    }
}

/// Container isolation setting (Docker/Podman sandbox).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode {
    #[default]
    Off,
    Strict,
    WithNetwork,
}

impl IsolationMode {
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn has_network(self) -> bool {
        matches!(self, Self::WithNetwork)
    }

    pub fn from_flags(enabled: bool, network: bool) -> Self {
        if !enabled {
            Self::Off
        } else if network {
            Self::WithNetwork
        } else {
            Self::Strict
        }
    }
}

/// User-facing settings persisted between desktop app launches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    pub server_name: String,
    pub port: u16,
    pub tunnel_mode: TunnelMode,
    pub no_auth: bool,
    pub read_only: bool,
    pub workspace: String,
    pub isolation: IsolationMode,
    pub remote_control: bool,
    pub token: Option<String>,
    pub auto_start: bool,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        let workspace = std::env::current_dir()
            .ok()
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."))
            .to_string_lossy()
            .into_owned();

        Self {
            server_name: rhm_core::policy::default_server_name(),
            port: 18096,
            tunnel_mode: TunnelMode::TailscaleFunnel,
            no_auth: false,
            read_only: false,
            workspace,
            isolation: IsolationMode::Off,
            remote_control: true,
            token: None,
            auto_start: true,
        }
    }
}

impl DesktopConfig {
    /// Ensure a non-empty bearer token exists when authentication is enabled.
    pub fn ensure_token(&mut self) -> String {
        if let Some(existing) = self
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return existing.to_string();
        }
        let fresh = generate_token();
        self.token = Some(fresh.clone());
        fresh
    }

    /// Replace the stored bearer token with a freshly generated one.
    pub fn regenerate_token(&mut self) -> String {
        let fresh = generate_token();
        self.token = Some(fresh.clone());
        fresh
    }

    /// Directory used to persist `config.json`, `.mcp_token`, and `.tsnet-state`.
    pub fn app_data_dir() -> PathBuf {
        #[cfg(windows)]
        {
            if let Some(appdata) = std::env::var_os("APPDATA") {
                return PathBuf::from(appdata).join("RemoteHarnessMCP");
            }
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("RemoteHarnessMCP");
        }
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(".config").join("RemoteHarnessMCP");
        }
        PathBuf::from(".remote-harness-mcp")
    }

    pub fn default_config_path() -> PathBuf {
        Self::app_data_dir().join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::default_config_path();
        Self::load_from(&path).unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&Self::default_config_path())
    }

    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let cfg: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse config JSON at {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, format!("{json}\n"))
            .with_context(|| format!("failed to write temp config {}", tmp.display()))?;
        std::fs::rename(&tmp, path).or_else(|_| {
            // Windows rename can fail if destination exists on some filesystems; fall back.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
        })?;
        Ok(())
    }
}

/// Generate a 64-hex-char bearer token (two concatenated UUIDv4s without hyphens).
pub fn generate_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("rhm-desktop-test-{}-{tag}", std::process::id()))
            .join("config.json")
    }

    #[test]
    fn config_round_trip_persists_all_fields() {
        let path = temp_config_path("roundtrip");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        let original = DesktopConfig {
            server_name: "matebook16".to_string(),
            port: 19001,
            tunnel_mode: TunnelMode::Cloudflare,
            no_auth: true,
            read_only: true,
            workspace: r"D:\MyProjects\demo".to_string(),
            isolation: IsolationMode::WithNetwork,
            remote_control: false,
            token: Some("abc123def456".to_string()),
            auto_start: false,
        };

        original.save_to(&path).expect("save config");
        let loaded = DesktopConfig::load_from(&path).expect("load config");
        assert_eq!(original, loaded);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ensure_and_regenerate_token_produce_distinct_tokens() {
        let mut cfg = DesktopConfig::default();
        assert!(cfg.token.is_none());
        let first = cfg.ensure_token();
        assert_eq!(first.len(), 64);
        assert_eq!(cfg.ensure_token(), first);

        let second = cfg.regenerate_token();
        assert_eq!(second.len(), 64);
        assert_ne!(first, second);
    }

    #[test]
    fn isolation_mode_flag_conversion() {
        assert_eq!(IsolationMode::from_flags(false, false), IsolationMode::Off);
        assert_eq!(IsolationMode::from_flags(false, true), IsolationMode::Off);
        assert_eq!(
            IsolationMode::from_flags(true, false),
            IsolationMode::Strict
        );
        assert_eq!(
            IsolationMode::from_flags(true, true),
            IsolationMode::WithNetwork
        );
    }
}
