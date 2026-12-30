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
    /// In-process OpenTunnel blind TLS bridge (`*.opentunnel.xyz`, E2EE, zero-config).
    #[default]
    #[serde(rename = "opentunnel")]
    OpenTunnel,
    /// In-process Tailscale Funnel (`tsnet`).
    TailscaleFunnel,
    /// In-process Cloudflare Quick Tunnel (QUIC, no binary).
    Cloudflare,
    /// Bind on `127.0.0.1` only without an external tunnel.
    Localhost,
}

impl TunnelMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenTunnel => "OpenTunnel",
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<serde_json::Value>,
    #[serde(default)]
    pub hid_backend: rhm_core::hid_input::InputBackendPreference,
    #[serde(default)]
    pub allow_elevated_input: bool,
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
            tunnel_mode: TunnelMode::OpenTunnel,
            no_auth: false,
            read_only: false,
            workspace,
            isolation: IsolationMode::Off,
            remote_control: true,
            token: None,
            auto_start: true,
            onboarding_completed: false,
            language: default_language(),
            theme: None,
            hid_backend: rhm_core::hid_input::InputBackendPreference::Auto,
            allow_elevated_input: false,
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
        use std::io::Write;
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let content = format!("{json}\n");

        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let tmp = path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("failed to create temp config {}", tmp.display()))?;

        if let Err(err) = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(err)
                .with_context(|| format!("failed to write temp config {}", tmp.display()));
        }
        drop(file);

        // Enforce exact 0o600 regardless of process umask before exposing at target path.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(err) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&tmp);
                return Err(err).with_context(|| {
                    format!("failed to set 0600 permissions on {}", tmp.display())
                });
            }
        }

        if let Err(rename_err) = std::fs::rename(&tmp, path).or_else(|_| {
            // Windows rename can fail if destination exists on some filesystems; fall back.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
        }) {
            let _ = std::fs::remove_file(&tmp);
            return Err(rename_err)
                .with_context(|| format!("failed to persist config to {}", path.display()));
        }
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
            theme: Some(serde_json::json!({"mode": "light", "preset": "arctic"})),
            hid_backend: rhm_core::hid_input::InputBackendPreference::HidDriverOnly,
            allow_elevated_input: true,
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

    #[test]
    fn save_to_overwrites_atomically_without_leaving_temp_files() {
        let path = temp_config_path("atomic-overwrite");
        let dir = path.parent().unwrap();
        let _ = std::fs::remove_dir_all(dir);

        let mut cfg = DesktopConfig {
            server_name: "first-name".to_string(),
            token: Some("secret-token-1".to_string()),
            ..DesktopConfig::default()
        };
        cfg.save_to(&path).expect("initial save");

        cfg.server_name = "second-name".to_string();
        cfg.token = Some("secret-token-2".to_string());
        cfg.save_to(&path).expect("overwrite save");

        let loaded = DesktopConfig::load_from(&path).expect("load overwritten");
        assert_eq!(loaded.server_name, "second-name");
        assert_eq!(loaded.token.as_deref(), Some("secret-token-2"));

        let entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read config dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_to_sets_0600_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_config_path("unix-perms");
        let dir = path.parent().unwrap();
        let _ = std::fs::remove_dir_all(dir);

        let cfg = DesktopConfig {
            token: Some("secret-bearer-token".to_string()),
            ..DesktopConfig::default()
        };
        cfg.save_to(&path).expect("save config");

        let mode = std::fs::metadata(&path)
            .expect("stat saved config")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.json must have 0600 permissions");

        let _ = std::fs::remove_dir_all(dir);
    }
}
