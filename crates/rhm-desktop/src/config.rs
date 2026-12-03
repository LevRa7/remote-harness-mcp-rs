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

/// Normalize a language code to `"ru"` or `"en"`.
pub fn normalize_language(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed == "ru"
        || trimmed.starts_with("ru-")
        || trimmed.starts_with("ru_")
        || trimmed == "russian"
    {
        "ru".to_string()
    } else {
        "en".to_string()
    }
}

/// Detect the default UI language (`"ru"` or `"en"`) from environment or OS locale.
pub fn default_language() -> String {
    for key in ["RHM_LANG", "LC_ALL", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return normalize_language(trimmed);
            }
        }
    }
    #[cfg(windows)]
    {
        // PRIMARYLANGID(LANGID) == lang_id & 0x03ff; LANG_RUSSIAN == 0x19.
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // SAFETY: Win32 GetUserDefaultUILanguage takes no parameters and returns a u16 LANGID.
        let lang_id = unsafe { GetUserDefaultUILanguage() };
        if (lang_id & 0x03ff) == 0x19 {
            return "ru".to_string();
        }
    }
    "en".to_string()
}

fn default_true() -> bool {
    true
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
    #[serde(default = "default_true")]
    pub onboarding_completed: bool,
    #[serde(default = "default_language")]
    pub language: String,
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
            onboarding_completed: false,
            language: default_language(),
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
        let mut cfg: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse config JSON at {}", path.display()))?;
        cfg.language = normalize_language(&cfg.language);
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

    #[test]
    fn normalize_language_handles_variants() {
        assert_eq!(normalize_language("ru"), "ru");
        assert_eq!(normalize_language("RU"), "ru");
        assert_eq!(normalize_language("ru-RU"), "ru");
        assert_eq!(normalize_language("ru_RU.UTF-8"), "ru");
        assert_eq!(normalize_language("russian"), "ru");
        assert_eq!(normalize_language("en"), "en");
        assert_eq!(normalize_language("en_US.UTF-8"), "en");
        assert_eq!(normalize_language(""), "en");
        assert_eq!(normalize_language("fr"), "en");
    }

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
            onboarding_completed: true,
            language: "ru".to_string(),
        };

        original.save_to(&path).expect("save config");
        let loaded = DesktopConfig::load_from(&path).expect("load config");
        assert_eq!(original, loaded);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn onboarding_completed_defaults_false_for_new_and_true_for_legacy_json() {
        let fresh = DesktopConfig::default();
        assert!(!fresh.onboarding_completed);

        let legacy_json = r#"{"server_name":"old-node","port":18096,"tunnel_mode":"cloudflare"}"#;
        let parsed: DesktopConfig = serde_json::from_str(legacy_json).expect("parse legacy json");
        assert!(parsed.onboarding_completed);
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
