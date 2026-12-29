//! Configuration schema, atomic private persistence, secret masking, and URL
//! validation for Orchestrator Mode.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::policy::default_config_dir;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_MAX_PARALLEL_RUNS: usize = 4;
pub const MAX_PARALLEL_RUNS_CAP: usize = 8;
/// Default subagent wall-clock timeout in seconds (`0` = unlimited; cancel manually if needed).
pub const DEFAULT_TIMEOUT_SEC: u64 = 0;
/// Default subagent inactivity timeout in seconds (`0` = disabled).
pub const DEFAULT_IDLE_TIMEOUT_SEC: u64 = 0;
pub const MIN_TIMEOUT_SEC: u64 = 0;
/// Maximum explicit finite timeout (24 hours). `0` means unlimited.
pub const MAX_TIMEOUT_SEC_CAP: u64 = 86_400;
/// Default TTL for cached CLI harness model lists (6 hours).
pub const DEFAULT_MODEL_CACHE_TTL_MS: u64 = 6 * 60 * 60 * 1000;

/// Current wall-clock timestamp in Unix milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

fn default_max_parallel_runs() -> usize {
    DEFAULT_MAX_PARALLEL_RUNS
}

fn default_timeout_sec() -> u64 {
    DEFAULT_TIMEOUT_SEC
}

fn default_idle_timeout_sec() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SEC
}

fn default_true() -> bool {
    true
}

/// Enforcement policy for Orchestrator Mode direct mutating tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementMode {
    Advisory,
    #[default]
    Lease,
}

impl EnforcementMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::Lease => "lease",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "advisory" => Some(Self::Advisory),
            "lease" => Some(Self::Lease),
            _ => None,
        }
    }
}

/// Functional role assigned to a CLI harness or HTTP API endpoint for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Fast,
    #[default]
    Coding,
    Review,
    Reasoning,
}

impl AgentRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Coding => "coding",
            Self::Review => "review",
            Self::Reasoning => "reasoning",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Self::Fast),
            "coding" => Some(Self::Coding),
            "review" => Some(Self::Review),
            "reasoning" => Some(Self::Reasoning),
            _ => None,
        }
    }
}

/// Built-in or custom CLI coding harness kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliHarnessKind {
    Agy,
    Codex,
    ClaudeCode,
    Dsh,
    OpenCode,
    Omp,
    Kimi,
    Copilot,
    Custom,
}

impl CliHarnessKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude_code",
            Self::Dsh => "dsh",
            Self::OpenCode => "open_code",
            Self::Omp => "omp",
            Self::Kimi => "kimi",
            Self::Copilot => "copilot",
            Self::Custom => "custom",
        }
    }

    pub fn default_id(&self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude",
            Self::Dsh => "dsh",
            Self::OpenCode => "opencode",
            Self::Omp => "omp",
            Self::Kimi => "kimi",
            Self::Copilot => "copilot",
            Self::Custom => "custom",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Agy => "Antigravity (agy)",
            Self::Codex => "OpenAI Codex CLI",
            Self::ClaudeCode => "Claude Code",
            Self::Dsh => "DeepSeek Harness (dsh)",
            Self::OpenCode => "OpenCode",
            Self::Omp => "Oh My Pi (omp)",
            Self::Kimi => "Kimi Code",
            Self::Copilot => "GitHub Copilot CLI",
            Self::Custom => "Custom CLI",
        }
    }
}

/// Provenance of a CLI harness configuration entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessSource {
    #[default]
    Builtin,
    Manifest,
    Custom,
}

/// Configuration for a local CLI subagent harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliHarnessConfig {
    pub id: String,
    pub name: String,
    pub kind: CliHarnessKind,
    #[serde(default)]
    pub enabled: bool,
    pub command: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub detected: bool,
    #[serde(default)]
    pub is_custom: bool,
    #[serde(default)]
    pub source: HarnessSource,
    #[serde(default)]
    pub args_template: Vec<String>,
    #[serde(default)]
    pub prompt_via_stdin: bool,
    #[serde(default)]
    pub blocked_patterns: Vec<String>,
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub discovered_models: Vec<String>,
    #[serde(default)]
    pub models_updated_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub role: AgentRole,
    #[serde(default = "default_true")]
    pub mutates_workspace: bool,
}

impl CliHarnessConfig {
    /// Returns `true` when the harness is detected and its cached model list is
    /// missing or older than `ttl_ms`.
    pub fn is_models_cache_stale(&self, now_ms: u64, ttl_ms: u64) -> bool {
        if !self.detected || self.is_custom {
            return false;
        }
        match self.models_updated_at_unix_ms {
            None => true,
            Some(ts) => self.discovered_models.is_empty() || now_ms.saturating_sub(ts) >= ttl_ms,
        }
    }

    /// Enforce `allowed_models` when configured (non-empty).
    pub fn check_model_allowed(&self, requested: Option<&str>) -> Result<Option<String>, String> {
        let candidate = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                self.default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .or_else(|| self.allowed_models.first().cloned());

        if !self.allowed_models.is_empty() {
            match &candidate {
                Some(model) if self.allowed_models.iter().any(|m| m == model) => Ok(candidate),
                Some(model) => Err(format!(
                    "model '{model}' is not in allowed_models for harness '{}' (allowed: {})",
                    self.id,
                    self.allowed_models.join(", ")
                )),
                None => Err(format!(
                    "harness '{}' requires a model from allowed_models ({})",
                    self.id,
                    self.allowed_models.join(", ")
                )),
            }
        } else {
            Ok(candidate)
        }
    }
}

/// Configuration for an OpenAI-compatible HTTP API endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEndpointConfig {
    pub id: String,
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub discovered_models: Vec<String>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_execution_mode: Option<String>,
    #[serde(default)]
    pub role: AgentRole,
    #[serde(default)]
    pub last_test_ok: Option<bool>,
    #[serde(default)]
    pub last_test_latency_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl fmt::Debug for ApiEndpointConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiEndpointConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field(
                "extra_headers",
                &sanitize_extra_headers(&self.extra_headers),
            )
            .field("enabled", &self.enabled)
            .field("discovered_models", &self.discovered_models)
            .field("allowed_models", &self.allowed_models)
            .field("default_model", &self.default_model)
            .field("default_execution_mode", &self.default_execution_mode)
            .field("role", &self.role)
            .field("last_test_ok", &self.last_test_ok)
            .field("last_test_latency_ms", &self.last_test_latency_ms)
            .field("last_error", &self.last_error)
            .finish()
    }
}

/// Return a copy of `extra_headers` with sensitive header values redacted.
///
/// Any header whose lowercase name contains `auth`, `key`, `token`, `secret`,
/// or `cookie` has its value replaced with `"<redacted>"`.
pub fn sanitize_extra_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let is_sensitive = lower.contains("auth")
                || lower.contains("key")
                || lower.contains("token")
                || lower.contains("secret")
                || lower.contains("cookie");
            let safe_val = if is_sensitive {
                "<redacted>".to_string()
            } else {
                v.clone()
            };
            (k.clone(), safe_val)
        })
        .collect()
}

impl ApiEndpointConfig {
    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }

    /// Masked hint for UI display (never returns the full key).
    pub fn api_key_hint(&self) -> Option<String> {
        let key = self.api_key.as_deref()?.trim();
        if key.is_empty() {
            return None;
        }
        let chars: Vec<char> = key.chars().collect();
        if chars.len() <= 8 {
            return Some("****".to_string());
        }
        let prefix: String = chars.iter().take(3).collect();
        let suffix: String = chars.iter().skip(chars.len() - 4).collect();
        Some(format!("{prefix}...{suffix}"))
    }

    pub fn to_snapshot(&self) -> ApiEndpointSnapshot {
        ApiEndpointSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            has_api_key: self.has_api_key(),
            api_key_hint: self.api_key_hint(),
            extra_headers: sanitize_extra_headers(&self.extra_headers),
            enabled: self.enabled,
            discovered_models: self.discovered_models.clone(),
            allowed_models: self.allowed_models.clone(),
            default_model: self.default_model.clone(),
            default_execution_mode: self.default_execution_mode.clone(),
            role: self.role,
            last_test_ok: self.last_test_ok,
            last_test_latency_ms: self.last_test_latency_ms,
            last_error: self.last_error.clone(),
        }
    }

    /// Resolve and validate the model for an HTTP endpoint call.
    pub fn resolve_model(&self, requested: Option<&str>) -> Result<String, String> {
        let candidate = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                self.default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .or_else(|| self.allowed_models.first().cloned())
            .or_else(|| self.discovered_models.first().cloned());

        let Some(model) = candidate else {
            return Err(format!(
                "no model specified and no default/discovered model configured for endpoint '{}'",
                self.id
            ));
        };

        if !self.allowed_models.is_empty() && !self.allowed_models.iter().any(|m| m == &model) {
            return Err(format!(
                "model '{model}' is not in allowed_models for endpoint '{}' (allowed: {})",
                self.id,
                self.allowed_models.join(", ")
            ));
        }
        Ok(model)
    }
}

/// Sanitized API endpoint view safe to expose over MCP or IPC (never includes raw `api_key`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEndpointSnapshot {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub discovered_models: Vec<String>,
    pub allowed_models: Vec<String>,
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_execution_mode: Option<String>,
    pub role: AgentRole,
    pub last_test_ok: Option<bool>,
    pub last_test_latency_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// Persisted Orchestrator Mode configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestratorConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub enforcement_mode: EnforcementMode,
    #[serde(default = "default_max_parallel_runs")]
    pub max_parallel_runs: usize,
    #[serde(default = "default_timeout_sec")]
    pub default_timeout_sec: u64,
    #[serde(default = "default_idle_timeout_sec")]
    pub idle_timeout_sec: u64,
    #[serde(default)]
    pub custom_instructions: Option<String>,
    #[serde(default)]
    pub cli_harnesses: Vec<CliHarnessConfig>,
    #[serde(default)]
    pub api_endpoints: Vec<ApiEndpointConfig>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            enabled: false,
            enforcement_mode: EnforcementMode::default(),
            max_parallel_runs: DEFAULT_MAX_PARALLEL_RUNS,
            default_timeout_sec: DEFAULT_TIMEOUT_SEC,
            idle_timeout_sec: DEFAULT_IDLE_TIMEOUT_SEC,
            custom_instructions: None,
            cli_harnesses: Vec::new(),
            api_endpoints: Vec::new(),
        }
    }
}

impl OrchestratorConfig {
    pub fn normalize(&mut self) {
        if self.schema_version == 0 {
            self.schema_version = CONFIG_SCHEMA_VERSION;
        }
        self.max_parallel_runs = self.max_parallel_runs.clamp(1, MAX_PARALLEL_RUNS_CAP);
        self.default_timeout_sec = self
            .default_timeout_sec
            .clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
        self.idle_timeout_sec = self
            .idle_timeout_sec
            .clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
        for h in &mut self.cli_harnesses {
            if h.is_custom && h.source == HarnessSource::Builtin {
                h.source = HarnessSource::Custom;
            }
        }
        if let Some(instructions) = &self.custom_instructions {
            if instructions.trim().is_empty() {
                self.custom_instructions = None;
            }
        }
    }

    pub fn to_sanitized_snapshot(&self, state_revision: u64) -> SanitizedOrchestratorSnapshot {
        SanitizedOrchestratorSnapshot {
            schema_version: self.schema_version,
            enabled: self.enabled,
            enforcement_mode: self.enforcement_mode,
            max_parallel_runs: self.max_parallel_runs,
            default_timeout_sec: self.default_timeout_sec,
            idle_timeout_sec: self.idle_timeout_sec,
            custom_instructions: self.custom_instructions.clone(),
            cli_harnesses: self.cli_harnesses.clone(),
            api_endpoints: self
                .api_endpoints
                .iter()
                .map(ApiEndpointConfig::to_snapshot)
                .collect(),
            state_revision,
        }
    }
}

/// Sanitized full snapshot safe for UI, MCP, and logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedOrchestratorSnapshot {
    pub schema_version: u32,
    pub enabled: bool,
    pub max_parallel_runs: usize,
    pub default_timeout_sec: u64,
    #[serde(default = "default_idle_timeout_sec")]
    pub idle_timeout_sec: u64,
    pub custom_instructions: Option<String>,
    pub cli_harnesses: Vec<CliHarnessConfig>,
    pub api_endpoints: Vec<ApiEndpointSnapshot>,
    #[serde(default)]
    pub enforcement_mode: EnforcementMode,
    pub state_revision: u64,
}

/// Default path for `orchestrator.json`.
pub fn default_orchestrator_config_path() -> PathBuf {
    default_config_dir().join("orchestrator.json")
}

/// Default directory for declarative CLI harness manifests (`harnesses.d`).
pub fn default_harnesses_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|p| p.join("harnesses.d"))
        .unwrap_or_else(|| crate::policy::default_config_dir().join("harnesses.d"))
}

/// Load configuration from `path`. Missing file yields default config.
pub fn load_config_from(path: &Path) -> Result<OrchestratorConfig, String> {
    if !path.exists() {
        return Ok(OrchestratorConfig::default());
    }
    let raw = fs::read_to_string(path).map_err(|err| {
        format!(
            "failed to read orchestrator config {}: {err}",
            path.display()
        )
    })?;
    let mut cfg: OrchestratorConfig = serde_json::from_str(&raw).map_err(|err| {
        format!(
            "failed to parse orchestrator config {}: {err}",
            path.display()
        )
    })?;
    cfg.normalize();
    Ok(cfg)
}

/// Atomically persist configuration to `path` with `0600` permissions on Unix.
pub fn save_config_to(path: &Path, cfg: &OrchestratorConfig) -> Result<(), String> {
    let mut normalized = cfg.clone();
    normalized.normalize();

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create orchestrator config directory {}: {err}",
                    parent.display()
                )
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
    }

    let payload = serde_json::to_string_pretty(&normalized)
        .map_err(|err| format!("failed to serialize orchestrator config: {err}"))?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("orchestrator.json");
    let temp_path = path.with_file_name(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));

    write_private_file(&temp_path, payload.as_bytes())?;

    if let Err(err) = replace_file_atomically(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!(
            "failed to atomically replace {}: {err}",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file_atomically(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    match fs::rename(temp_path, path) {
        Ok(()) => Ok(()),
        // `std::fs::rename` normally passes `MOVEFILE_REPLACE_EXISTING`, but
        // some filesystems/AV filters still reject replacing an existing
        // destination. Drop it and retry once; the temp file is intact.
        Err(first_err) if path.exists() => match fs::remove_file(path) {
            Ok(()) => fs::rename(temp_path, path),
            Err(_) => Err(first_err),
        },
        Err(err) => Err(err),
    }
}

#[cfg(not(windows))]
fn replace_file_atomically(temp_path: &Path, path: &Path) -> std::io::Result<()> {
    fs::rename(temp_path, path)
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options
        .open(path)
        .map_err(|err| format!("failed to open temp config {}: {err}", path.display()))?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!(
            "failed to write temp config {}: {err}",
            path.display()
        ));
    }
    Ok(())
}

/// Validate an API endpoint base URL.
///
/// Allows `https://` for any valid host, or `http://` ONLY for loopback hosts
/// (`127.0.0.1`, `localhost`, `[::1]`). Strips trailing slashes.
pub fn validate_endpoint_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("endpoint base_url cannot be empty".to_string());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            "endpoint base_url must not contain whitespace or control characters".to_string(),
        );
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("endpoint base_url must not contain query parameters or fragments".to_string());
    }

    let (is_https, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(
            "endpoint base_url must use https:// or loopback http:// (127.0.0.1, localhost, [::1])"
                .to_string(),
        );
    };

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("endpoint base_url is missing a host".to_string());
    }
    if authority.contains('@') {
        return Err("endpoint base_url must not embed userinfo credentials".to_string());
    }

    let (host, port_opt) = split_host_port(authority)?;
    if host.is_empty() {
        return Err("endpoint base_url is missing a host".to_string());
    }
    if let Some(port) = port_opt {
        if port.is_empty() || port.parse::<u16>().is_err() {
            return Err(format!("endpoint base_url has invalid port: '{port}'"));
        }
    }

    if !is_https && !is_loopback_http_host(host) {
        return Err(format!(
            "plain http:// is only allowed for loopback hosts (127.0.0.1, localhost, [::1]); got '{host}'"
        ));
    }

    // Reject IP-literal SSRF targets up front. Hostnames are resolved and
    // checked immediately before an outbound connection is made by
    // [`resolve_and_validate_endpoint`].
    if let Some(ip) = parse_host_ip_literal(host) {
        validate_resolved_ips(host, [ip])?;
    }

    let normalized = trimmed.trim_end_matches('/').to_string();
    Ok(normalized)
}

/// Return `true` when `ip` is an SSRF-sensitive destination that outbound
/// endpoint requests must never contact (loopback is intentionally allowed
/// because local endpoints are an explicit supported configuration).
///
/// Blocked IPv4: RFC1918 private, link-local/metadata (`169.254.0.0/16`),
/// carrier-grade NAT (`100.64.0.0/10`), `0.0.0.0/8`, IETF protocol
/// assignments (`192.0.0.0/24`), benchmarking (`198.18.0.0/15`), multicast,
/// broadcast, documentation, and reserved (`240.0.0.0/4`) ranges.
///
/// Blocked IPv6: unique-local (`fc00::/7`), link-local (`fe80::/10`),
/// deprecated site-local (`fec0::/10`), multicast (`ff00::/8`), unspecified,
/// NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), discard (`100::/64`),
/// documentation (`2001:db8::/32`), Teredo (`2001::/32`), 6to4 (`2002::/16`),
/// and IPv4-mapped/compatible addresses that resolve to a blocked IPv4 target.
pub fn is_ssrf_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_ssrf_blocked_v4(v4),
        IpAddr::V6(v6) => is_ssrf_blocked_v6(v6),
    }
}

fn is_ssrf_blocked_v4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() {
        return false;
    }
    let octets = ip.octets();
    ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || octets[0] == 0
        || (octets[0] == 100 && (octets[1] & 0xc0) == 0x40)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        || octets[0] >= 240
}

fn is_ssrf_blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() {
        return false;
    }
    if ip.is_unspecified() {
        return true;
    }
    // IPv4-mapped (::ffff:a.b.c.d) and deprecated IPv4-compatible addresses
    // must be evaluated against the embedded IPv4 target so that e.g.
    // `::ffff:169.254.169.254` cannot bypass the IPv4 rules.
    if let Some(v4) = ip.to_ipv4() {
        return is_ssrf_blocked_v4(v4);
    }
    let segments = ip.segments();
    let unique_local = (segments[0] & 0xfe00) == 0xfc00;
    let link_local = (segments[0] & 0xffc0) == 0xfe80;
    let site_local = (segments[0] & 0xffc0) == 0xfec0;
    let multicast = (segments[0] & 0xff00) == 0xff00;
    let nat64_well_known = segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0;
    let nat64_local = segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001;
    let discard = segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let teredo = segments[0] == 0x2001 && segments[1] == 0x0000;
    let six_to_four = segments[0] == 0x2002;
    unique_local
        || link_local
        || site_local
        || multicast
        || nat64_well_known
        || nat64_local
        || discard
        || documentation
        || teredo
        || six_to_four
}

/// Validate a set of already-resolved IPs for `host`, rejecting the request if
/// any address is an SSRF target or if resolution produced no addresses.
pub fn validate_resolved_ips<I>(host: &str, ips: I) -> Result<(), String>
where
    I: IntoIterator<Item = IpAddr>,
{
    let mut saw_address = false;
    for ip in ips {
        saw_address = true;
        if is_ssrf_blocked_ip(ip) {
            return Err(format!(
                "endpoint host '{host}' resolves to blocked SSRF target {ip}; private, link-local, and metadata addresses are not allowed"
            ));
        }
    }
    if !saw_address {
        return Err(format!(
            "endpoint host '{host}' did not resolve to any IP address"
        ));
    }
    Ok(())
}

/// Resolve `base_url`'s host and reject private/link-local/metadata targets
/// before an outbound HTTP connection is opened.
///
/// All resolved addresses must pass [`is_ssrf_blocked_ip`] (fail closed on a
/// mixed answer). Literal loopback hosts remain valid for local endpoints.
pub fn resolve_and_validate_endpoint(base_url: &str) -> Result<(), String> {
    let normalized = validate_endpoint_url(base_url)?;
    let (is_https, rest) = if let Some(rest) = normalized.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = normalized.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err("endpoint base_url must use https:// or loopback http://".to_string());
    };
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port_opt) = split_host_port(authority)?;
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);

    if let Some(ip) = parse_host_ip_literal(host) {
        return validate_resolved_ips(host, [ip]);
    }

    let port = match port_opt {
        Some(port) => port
            .parse::<u16>()
            .map_err(|_| format!("endpoint base_url has invalid port: '{port}'"))?,
        None if is_https => 443,
        None => 80,
    };

    let resolved: Vec<IpAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|err| format!("failed to resolve endpoint host '{host}': {err}"))?
        .map(|addr| addr.ip())
        .collect();
    validate_resolved_ips(host, resolved)
}

fn parse_host_ip_literal(host: &str) -> Option<IpAddr> {
    let inner = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    inner.parse::<IpAddr>().ok()
}

fn is_loopback_http_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" {
        return true;
    }
    if let Some(inner) = lower.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return match inner.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(v6)) => {
                let is_v4_mapped = matches!(v6.segments(), [0, 0, 0, 0, 0, 0xffff, _, _]);
                v6.is_loopback() && !v6.is_unspecified() && !is_v4_mapped
            }
            _ => false,
        };
    }
    match lower.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() && !v4.is_unspecified(),
        _ => false,
    }
}

fn split_host_port(authority: &str) -> Result<(&str, Option<&str>), String> {
    if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err("endpoint base_url has unterminated IPv6 bracket".to_string());
        };
        let host = &authority[..=end_bracket];
        let after = &authority[end_bracket + 1..];
        if after.is_empty() {
            Ok((host, None))
        } else if let Some(port) = after.strip_prefix(':') {
            Ok((host, Some(port)))
        } else {
            Err("endpoint base_url has invalid characters after IPv6 host".to_string())
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err("IPv6 hosts must be enclosed in brackets".to_string());
        }
        Ok((host, Some(port)))
    } else {
        Ok((authority, None))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::IpAddr;
    use std::path::{Path, PathBuf};

    use uuid::Uuid;

    use super::{
        default_harnesses_dir, is_ssrf_blocked_ip, load_config_from, resolve_and_validate_endpoint,
        save_config_to, validate_endpoint_url, validate_resolved_ips, AgentRole, CliHarnessConfig,
        CliHarnessKind, EnforcementMode, HarnessSource, OrchestratorConfig,
    };

    #[test]
    fn cli_harness_config_backward_compat_and_normalize_source() {
        let legacy_json = r#"{
            "id": "my_custom",
            "name": "My Custom",
            "kind": "custom",
            "enabled": false,
            "command": "my-cli",
            "is_custom": true
        }"#;
        let parsed: CliHarnessConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.source, HarnessSource::Builtin);
        assert!(parsed.blocked_patterns.is_empty());

        let mut cfg = OrchestratorConfig::default();
        cfg.cli_harnesses.push(parsed);
        cfg.cli_harnesses.push(CliHarnessConfig {
            id: "from_manifest".to_string(),
            name: "From Manifest".to_string(),
            kind: CliHarnessKind::Custom,
            enabled: false,
            command: "manifest-cli".to_string(),
            version: None,
            detected: false,
            is_custom: true,
            source: HarnessSource::Manifest,
            args_template: Vec::new(),
            prompt_via_stdin: false,
            blocked_patterns: vec!["--danger".to_string()],
            providers: Vec::new(),
            discovered_models: Vec::new(),
            models_updated_at_unix_ms: None,
            allowed_models: Vec::new(),
            default_model: None,
            role: AgentRole::Coding,
            mutates_workspace: true,
        });
        cfg.normalize();

        assert_eq!(cfg.cli_harnesses[0].source, HarnessSource::Custom);
        assert_eq!(cfg.cli_harnesses[1].source, HarnessSource::Manifest);
    }

    #[test]
    fn default_harnesses_dir_resolves_sibling_directory() {
        let cfg_path = Path::new("/etc/rhm/orchestrator.json");
        assert_eq!(
            default_harnesses_dir(cfg_path),
            PathBuf::from("/etc/rhm/harnesses.d")
        );
    }

    #[test]
    fn validate_endpoint_url_loopback_and_https_rules() {
        // Allowed https:// remote endpoints
        assert_eq!(
            validate_endpoint_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            validate_endpoint_url("https://8.8.8.8:8443/v1").unwrap(),
            "https://8.8.8.8:8443/v1"
        );
        // Private IPv4 literals are SSRF targets and rejected even over https.
        assert!(validate_endpoint_url("https://192.168.1.50:8443/v1").is_err());

        // Allowed http:// loopback endpoints
        assert_eq!(
            validate_endpoint_url("http://localhost:8080/v1/").unwrap(),
            "http://localhost:8080/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://LOCALHOST:11434/v1").unwrap(),
            "http://LOCALHOST:11434/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://127.0.0.1:11434/v1").unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://127.0.0.2:8000/v1").unwrap(),
            "http://127.0.0.2:8000/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://[::1]:11434/v1").unwrap(),
            "http://[::1]:11434/v1"
        );

        // Explicitly rejected http:// hosts (unspecified, IPv4-mapped IPv6, numeric forms, remote)
        assert!(validate_endpoint_url("http://0.0.0.0:8080/v1").is_err());
        assert!(validate_endpoint_url("http://0.0.0.0/v1").is_err());
        assert!(validate_endpoint_url("http://[::]:8080/v1").is_err());
        assert!(validate_endpoint_url("http://[::ffff:127.0.0.1]:8080/v1").is_err());
        assert!(validate_endpoint_url("http://[::ffff:7f00:1]:8080/v1").is_err());
        assert!(validate_endpoint_url("http://[127.0.0.1]:8080/v1").is_err());
        assert!(validate_endpoint_url("http://2130706433:8080/v1").is_err());
        assert!(validate_endpoint_url("http://0x7f000001:8080/v1").is_err());
        assert!(validate_endpoint_url("http://127.1:8080/v1").is_err());
        assert!(validate_endpoint_url("http://192.168.1.10:8000/v1").is_err());
        assert!(validate_endpoint_url("http://example.com/v1").is_err());
    }

    #[test]
    fn ssrf_blocked_ip_ranges_reject_private_link_local_and_metadata_targets() {
        for raw in [
            "169.254.169.254", // AWS/GCP/Azure metadata
            "169.254.0.1",     // link-local
            "10.0.0.1",        // RFC1918
            "172.16.0.1",      // RFC1918
            "172.31.255.255",  // RFC1918
            "192.168.0.1",     // RFC1918
            "100.64.0.1",      // carrier-grade NAT
            "100.100.100.200", // Alibaba metadata
            "0.0.0.0",
            "0.1.2.3",
            "192.0.0.192", // Oracle metadata
            "198.18.0.1",  // benchmarking
            "224.0.0.1",   // multicast
            "255.255.255.255",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_ssrf_blocked_ip(ip), "{raw} must be blocked");
        }

        for raw in [
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "::",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "64:ff9b::169.254.169.254", // NAT64 well-known (64:ff9b::/96)
            "64:ff9b:1::10.0.0.1",      // NAT64 local-use (64:ff9b:1::/48)
            "100::1",                   // discard (100::/64)
            "2001:db8::1",              // documentation (2001:db8::/32)
            "2001::1",                  // Teredo (2001::/32)
            "2002:a00:1::1",            // 6to4 (2002::/16)
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_ssrf_blocked_ip(ip), "{raw} must be blocked");
        }

        for raw in [
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_ssrf_blocked_ip(ip), "{raw} must remain allowed");
        }
    }

    #[test]
    fn endpoint_validation_rejects_ssrf_literals_before_connect() {
        for raw in [
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/v1",
            "https://172.16.0.1/v1",
            "https://192.168.1.10/v1",
            "https://[fd00::1]/v1",
            "https://[fe80::1]/v1",
            "https://[::ffff:169.254.169.254]/v1",
        ] {
            let err = validate_endpoint_url(raw).expect_err(raw);
            assert!(
                err.contains("SSRF") || err.contains("blocked"),
                "unexpected error for {raw}: {err}"
            );
        }

        // Explicit loopback endpoints and public literals remain supported.
        assert!(validate_endpoint_url("http://127.0.0.1:11434/v1").is_ok());
        assert!(validate_endpoint_url("https://[::1]:8443/v1").is_ok());
        assert!(validate_endpoint_url("https://8.8.8.8/v1").is_ok());

        // Resolution helpers fail closed on empty/mixed answers.
        assert!(validate_resolved_ips("example.com", Vec::<IpAddr>::new()).is_err());
        assert!(validate_resolved_ips(
            "mixed.example.com",
            ["8.8.8.8".parse().unwrap(), "10.0.0.1".parse().unwrap()]
        )
        .is_err());
        assert!(resolve_and_validate_endpoint("https://127.0.0.1:8443/v1").is_ok());
        assert!(resolve_and_validate_endpoint("https://169.254.169.254/v1").is_err());
    }

    #[test]
    fn enforcement_mode_defaults_to_lease_and_deserializes_explicit_modes() {
        assert_eq!(
            OrchestratorConfig::default().enforcement_mode,
            EnforcementMode::Lease
        );

        let legacy_json = r#"{
            "schema_version": 1,
            "enabled": true,
            "max_parallel_runs": 4,
            "default_timeout_sec": 0
        }"#;
        let parsed: OrchestratorConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.enforcement_mode, EnforcementMode::Lease);
        assert_eq!(
            parsed.to_sanitized_snapshot(1).enforcement_mode,
            EnforcementMode::Lease
        );

        let advisory_json = r#"{
            "enabled": true,
            "enforcement_mode": "advisory"
        }"#;
        let parsed_advisory: OrchestratorConfig = serde_json::from_str(advisory_json).unwrap();
        assert_eq!(parsed_advisory.enforcement_mode, EnforcementMode::Advisory);

        let lease_json = r#"{
            "enabled": true,
            "enforcement_mode": "lease"
        }"#;
        let parsed_lease: OrchestratorConfig = serde_json::from_str(lease_json).unwrap();
        assert_eq!(parsed_lease.enforcement_mode, EnforcementMode::Lease);
        assert_eq!(
            EnforcementMode::parse("LEASE"),
            Some(EnforcementMode::Lease)
        );
        assert_eq!(
            EnforcementMode::parse("advisory"),
            Some(EnforcementMode::Advisory)
        );
        assert_eq!(EnforcementMode::parse("invalid"), None);
    }

    #[test]
    fn timeout_defaults_and_legacy_idle_timeout_deserialization() {
        let def = OrchestratorConfig::default();
        assert_eq!(def.default_timeout_sec, 0);
        assert_eq!(def.idle_timeout_sec, 0);

        let snap = def.to_sanitized_snapshot(1);
        assert_eq!(snap.default_timeout_sec, 0);
        assert_eq!(snap.idle_timeout_sec, 0);

        // Legacy JSON missing both timeout fields falls back to 0 (disabled) for both.
        let legacy_json = r#"{
            "schema_version": 1,
            "enabled": true,
            "max_parallel_runs": 4
        }"#;
        let mut parsed: OrchestratorConfig = serde_json::from_str(legacy_json).unwrap();
        parsed.normalize();
        assert_eq!(parsed.default_timeout_sec, 0);
        assert_eq!(parsed.idle_timeout_sec, 0);

        // Explicit idle_timeout_sec=0 disables idle timeout; huge values clamp to 86400.
        let zero_json = r#"{"idle_timeout_sec": 0}"#;
        let mut zero_cfg: OrchestratorConfig = serde_json::from_str(zero_json).unwrap();
        zero_cfg.normalize();
        assert_eq!(zero_cfg.idle_timeout_sec, 0);

        let over_json = r#"{"idle_timeout_sec": 999999}"#;
        let mut over_cfg: OrchestratorConfig = serde_json::from_str(over_json).unwrap();
        over_cfg.normalize();
        assert_eq!(over_cfg.idle_timeout_sec, 86_400);
    }

    #[test]
    fn save_config_to_replaces_existing_file_and_cleans_up_temp_files_on_failure() {
        let dir = std::env::temp_dir().join(format!("rhm-cfg-save-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("orchestrator.json");

        let cfg1 = OrchestratorConfig {
            enabled: false,
            ..Default::default()
        };
        save_config_to(&cfg_path, &cfg1).unwrap();
        assert!(!load_config_from(&cfg_path).unwrap().enabled);

        let cfg2 = OrchestratorConfig {
            enabled: true,
            ..Default::default()
        };
        save_config_to(&cfg_path, &cfg2).unwrap();
        assert!(load_config_from(&cfg_path).unwrap().enabled);

        // Renaming a file over a directory fails on all platforms; temp file must be cleaned up.
        let target_dir = dir.join("not-a-file");
        fs::create_dir_all(&target_dir).unwrap();
        assert!(save_config_to(&target_dir, &cfg2).is_err());

        let leftover_temps = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
            .count();
        assert_eq!(leftover_temps, 0, "failed save must clean up temp files");

        let _ = fs::remove_dir_all(&dir);
    }
}
