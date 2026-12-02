//! One-shot CLI control subcommands for `rhm` (analogous to Python `core/menu.py`).
//!
//! Probes the running local `rhm-node` HTTP/MCP server (`/health` and `/mcp`) using
//! connection settings resolved from CLI flags, `%APPDATA%\RemoteHarnessMCP\config.json`
//! (or `~/.config/RemoteHarnessMCP/config.json`), and `./.mcp_token`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Subcommand, ValueEnum};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};

/// Default port used by `rhm-node` when no explicit port or config port is set.
pub const DEFAULT_NODE_PORT: u16 = 18096;

/// Subcommands supported by the `rhm` CLI.
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum Commands {
    /// Show status of the local running node (ONLINE/OFFLINE, mode, workspace, sessions).
    Status {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Switch the running node's access mode (`read_only` or `full`).
    Mode {
        /// Target access mode.
        #[arg(value_enum)]
        mode: AccessModeArg,
    },
    /// Change the running node's working directory (workspace).
    Cd {
        /// Target directory path.
        path: String,
    },
    /// Configure container/workspace isolation on the running node.
    Isolation {
        /// Isolation level (`off`, `strict`, `with_network`, or `on`).
        #[arg(value_enum)]
        mode: IsolationArg,
    },
    /// Enable or disable remote control lock on the running node.
    #[command(name = "remote-control")]
    RemoteControl {
        /// Desired remote control state (`on` or `off`).
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Pause tool execution on the running node.
    Pause,
    /// Resume tool execution on the running node.
    Resume,
    /// Print the local/configured MCP endpoint URL and bearer token.
    Endpoint {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Open the interactive console TUI attached to the running local node.
    Tui,
    /// Explicitly start the standalone MCP node server.
    Start,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum AccessModeArg {
    #[value(name = "read_only", alias = "read-only")]
    ReadOnly,
    #[value(name = "full", alias = "approval")]
    Full,
}

impl AccessModeArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum IsolationArg {
    #[value(name = "off")]
    Off,
    #[value(name = "strict")]
    Strict,
    #[value(name = "with_network", alias = "with-network")]
    WithNetwork,
    #[value(name = "on")]
    On,
}

impl IsolationArg {
    pub fn to_flags(self) -> (bool, bool) {
        match self {
            Self::Off => (false, false),
            Self::Strict | Self::On => (true, false),
            Self::WithNetwork => (true, true),
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ToggleArg {
    #[value(name = "on")]
    On,
    #[value(name = "off")]
    Off,
}

impl ToggleArg {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

/// Subset of fields from `%APPDATA%\RemoteHarnessMCP\config.json` /
/// `~/.config/RemoteHarnessMCP/config.json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StoredNodeConfig {
    pub server_name: Option<String>,
    pub port: Option<u16>,
    pub no_auth: Option<bool>,
    pub token: Option<String>,
    pub workspace: Option<String>,
}

/// Resolved connection target for local CLI control requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlTarget {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub no_auth: bool,
}

impl ControlTarget {
    /// Normalize wildcard bind addresses (`0.0.0.0`, `::`) to loopback for client probes.
    pub fn probe_host(&self) -> &str {
        let trimmed = self.host.trim();
        if trimmed.is_empty() || trimmed == "0.0.0.0" || trimmed == "::" || trimmed == "[::]" {
            "127.0.0.1"
        } else {
            trimmed
        }
    }

    pub fn base_url(&self) -> String {
        let host = self.probe_host();
        if host.contains(':') && !host.starts_with('[') {
            format!("http://[{host}]:{}", self.port)
        } else {
            format!("http://{host}:{}", self.port)
        }
    }

    pub fn health_url(&self) -> String {
        format!("{}/health", self.base_url())
    }

    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base_url())
    }
}

/// Default application config directory (`%APPDATA%\RemoteHarnessMCP` on Windows,
/// `$XDG_CONFIG_HOME/RemoteHarnessMCP` or `~/.config/RemoteHarnessMCP` elsewhere).
pub fn default_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed).join("RemoteHarnessMCP"));
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join("AppData")
                        .join("Roaming")
                        .join("RemoteHarnessMCP"),
                );
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("RemoteHarnessMCP"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("RemoteHarnessMCP"),
            );
        }
    }
    None
}

fn read_non_empty_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn load_stored_config(path: &Path) -> Option<StoredNodeConfig> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<StoredNodeConfig>(&raw).ok()
}

/// Resolve the target host, port, and bearer token from CLI flags, stored config,
/// and token files.
pub fn resolve_target(
    host: &str,
    port: u16,
    token: Option<&str>,
    no_auth: bool,
    token_file: &Path,
) -> ControlTarget {
    let config_dir = default_config_dir();
    let config_path = config_dir.as_ref().map(|dir| dir.join("config.json"));
    let config_token_path = config_dir.as_ref().map(|dir| dir.join(".mcp_token"));
    resolve_target_with_paths(
        host,
        port,
        token,
        no_auth,
        config_path.as_deref(),
        config_token_path.as_deref(),
        token_file,
    )
}

/// Deterministic helper for resolving connection settings with explicit file paths.
pub fn resolve_target_with_paths(
    host: &str,
    port: u16,
    cli_token: Option<&str>,
    cli_no_auth: bool,
    config_json_path: Option<&Path>,
    config_token_path: Option<&Path>,
    cli_token_file: &Path,
) -> ControlTarget {
    let stored = config_json_path.and_then(load_stored_config);

    // If the user left `--port` at the default (18096), allow config.json to override it.
    let resolved_port = if port != DEFAULT_NODE_PORT {
        port
    } else if let Some(cfg_port) = stored.as_ref().and_then(|c| c.port).filter(|&p| p > 0) {
        cfg_port
    } else {
        port
    };

    let explicit_cli_token = cli_token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToString::to_string);

    let resolved_no_auth = if cli_no_auth {
        true
    } else if explicit_cli_token.is_some() {
        false
    } else {
        stored.as_ref().and_then(|c| c.no_auth).unwrap_or(false)
    };

    let resolved_token = if resolved_no_auth {
        None
    } else {
        explicit_cli_token
            .or_else(|| {
                stored
                    .as_ref()
                    .and_then(|c| c.token.as_deref())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(ToString::to_string)
            })
            .or_else(|| config_token_path.and_then(read_non_empty_file))
            .or_else(|| read_non_empty_file(cli_token_file))
    };

    ControlTarget {
        host: host.to_string(),
        port: resolved_port,
        token: resolved_token,
        no_auth: resolved_no_auth,
    }
}

fn build_http_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("failed to build HTTP client")
}

/// Execute a one-shot CLI control command against the local node.
///
/// Returns `Ok(())` on completion (printing output to stdout).
pub async fn run_control_command(cmd: &Commands, target: &ControlTarget) -> Result<()> {
    match cmd {
        Commands::Status { json } => run_status(target, *json).await,
        Commands::Mode { mode } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "mode",
                    "mode": mode.as_str(),
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::Cd { path } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "cd",
                    "path": path,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::Isolation { mode } => {
            let (enabled, network) = mode.to_flags();
            let result = call_node_control(
                target,
                json!({
                    "action": "sandbox",
                    "enabled": enabled,
                    "network": network,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::RemoteControl { state } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "remote_control",
                    "enabled": state.is_enabled(),
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::Pause => {
            let result = call_node_control(target, json!({ "action": "pause" })).await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::Resume => {
            let result = call_node_control(target, json!({ "action": "resume" })).await?;
            print_control_result(&result);
            Ok(())
        }
        Commands::Endpoint { json } => {
            print_endpoint(target, *json)?;
            Ok(())
        }
        Commands::Tui => crate::tui::run_tui(target).await,
        Commands::Start => {
            bail!("`rhm start` must be handled by the server entrypoint")
        }
    }
}

async fn run_status(target: &ControlTarget, as_json: bool) -> Result<()> {
    let client = build_http_client()?;
    let health_url = target.health_url();
    let mcp_url = target.mcp_url();

    match client.get(&health_url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let payload: Value = resp
                .json()
                .await
                .context("node /health returned invalid JSON")?;
            let node_name = payload
                .get("server_name")
                .or_else(|| payload.get("server"))
                .or_else(|| payload.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let read_only = payload
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mode = if read_only { "read_only" } else { "full" };
            let workspace = payload
                .get("workspace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let active_sse_sessions = payload
                .get("active_sse_sessions")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let version = payload.get("version").and_then(Value::as_str);

            if as_json {
                let out = json!({
                    "online": true,
                    "status": "ONLINE",
                    "node": node_name,
                    "version": version,
                    "endpoint": mcp_url,
                    "mode": mode,
                    "read_only": read_only,
                    "workspace": workspace,
                    "active_sse_sessions": active_sse_sessions,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Status:    ONLINE");
                if let Some(ver) = version {
                    println!("Node:      {node_name} (v{ver})");
                } else {
                    println!("Node:      {node_name}");
                }
                println!("Endpoint:  {mcp_url}");
                println!("Mode:      {mode}");
                println!("Workspace: {workspace}");
                println!("Sessions:  {active_sse_sessions} active SSE");
            }
            Ok(())
        }
        Ok(resp) => {
            let status = resp.status();
            if as_json {
                let out = json!({
                    "online": false,
                    "status": "OFFLINE",
                    "endpoint": mcp_url,
                    "error": format!("HTTP {status}"),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Status:    OFFLINE");
                println!("Endpoint:  {mcp_url}");
                println!("Error:     HTTP {status}");
            }
            Ok(())
        }
        Err(err) => {
            if as_json {
                let out = json!({
                    "online": false,
                    "status": "OFFLINE",
                    "endpoint": mcp_url,
                    "error": err.to_string(),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!("Status:    OFFLINE");
                println!("Endpoint:  {mcp_url}");
                println!("Error:     {err}");
            }
            Ok(())
        }
    }
}

fn print_endpoint(target: &ControlTarget, as_json: bool) -> Result<()> {
    let mcp_url = target.mcp_url();
    if as_json {
        let out = json!({
            "endpoint": mcp_url,
            "no_auth": target.no_auth,
            "token": target.token,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("Endpoint: {mcp_url}");
        if target.no_auth {
            println!("Auth:     no-auth (authentication disabled)");
        } else if let Some(ref tok) = target.token {
            println!("Token:    {tok}");
        } else {
            println!("Token:    (not found — pass --token or check config.json / .mcp_token)");
        }
    }
    Ok(())
}

/// Send a local control request to `/local/control` (direct loopback, `_origin="local"`),
/// falling back to JSON-RPC `tools/call` on `/mcp` if the server does not expose `/local/control`.
pub async fn call_node_control(target: &ControlTarget, arguments: Value) -> Result<Value> {
    let client = build_http_client()?;
    let local_url = format!("{}/local/control", target.base_url());
    let mut local_req = client.post(&local_url).json(&arguments);
    if !target.no_auth {
        if let Some(ref tok) = target.token {
            local_req = local_req.bearer_auth(tok);
        }
    }
    let local_resp = local_req
        .send()
        .await
        .with_context(|| format!("failed to connect to local node at {local_url}"))?;
    let local_status = local_resp.status();
    if local_status != reqwest::StatusCode::NOT_FOUND {
        if local_status == reqwest::StatusCode::UNAUTHORIZED
            || local_status == reqwest::StatusCode::FORBIDDEN
        {
            bail!(
                "authentication failed (HTTP {local_status}) at {local_url} вЂ” pass --token <TOKEN> or verify config.json / .mcp_token"
            );
        }
        let body: Value = local_resp
            .json()
            .await
            .context("local node returned invalid JSON response")?;
        if body.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(body.get("result").cloned().unwrap_or(Value::Null));
        }
        let err = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("local control command failed");
        bail!("{err}");
    }

    let url = target.mcp_url();
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "node_control",
            "arguments": arguments,
        }
    });

    let mut req = client.post(&url).json(&body);
    if !target.no_auth {
        if let Some(ref tok) = target.token {
            req = req.bearer_auth(tok);
        }
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to connect to local node at {url}"))?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        bail!(
            "authentication failed (HTTP {status}) at {url} — pass --token <TOKEN> or verify config.json / .mcp_token"
        );
    }
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("local node returned HTTP {status}: {text}");
    }

    let rpc: Value = resp
        .json()
        .await
        .context("local node returned invalid JSON-RPC response")?;

    if let Some(err) = rpc.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        bail!("node_control RPC error: {msg}");
    }

    let result = rpc
        .get("result")
        .ok_or_else(|| anyhow!("missing `result` in JSON-RPC response"))?;

    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if is_error {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            if let Some(err_msg) = parsed.get("error").and_then(Value::as_str) {
                bail!("{err_msg}");
            }
        }
        if !text.is_empty() {
            bail!("{text}");
        }
        bail!("node_control returned an error");
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        Ok(parsed)
    } else {
        Ok(json!({ "message": text }))
    }
}

fn print_control_result(value: &Value) {
    if let Some(msg) = value.get("message").and_then(Value::as_str) {
        if !msg.is_empty() {
            println!("{msg}");
            return;
        }
    }
    if let Ok(pretty) = serde_json::to_string_pretty(value) {
        println!("{pretty}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rhm-cli-control-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn probe_host_normalizes_wildcards_to_loopback() {
        let t = ControlTarget {
            host: "0.0.0.0".to_string(),
            port: 18096,
            token: None,
            no_auth: false,
        };
        assert_eq!(t.probe_host(), "127.0.0.1");
        assert_eq!(t.health_url(), "http://127.0.0.1:18096/health");
        assert_eq!(t.mcp_url(), "http://127.0.0.1:18096/mcp");

        let t6 = ControlTarget {
            host: "::".to_string(),
            port: 9000,
            token: None,
            no_auth: false,
        };
        assert_eq!(t6.probe_host(), "127.0.0.1");
        assert_eq!(t6.mcp_url(), "http://127.0.0.1:9000/mcp");
    }

    #[test]
    fn resolve_target_discovers_port_and_token_from_config_json() {
        let dir = unique_temp_dir("config");
        let cfg_path = dir.join("config.json");
        let tok_path = dir.join(".mcp_token");
        let local_tok = dir.join("local.token");
        fs::write(
            &cfg_path,
            r#"{"port": 19123, "token": "cfg-secret-token", "no_auth": false}"#,
        )
        .unwrap();
        fs::write(&local_tok, "local-fallback-token").unwrap();

        let target = resolve_target_with_paths(
            "127.0.0.1",
            DEFAULT_NODE_PORT,
            None,
            false,
            Some(&cfg_path),
            Some(&tok_path),
            &local_tok,
        );
        assert_eq!(target.port, 19123);
        assert_eq!(target.token.as_deref(), Some("cfg-secret-token"));
        assert!(!target.no_auth);

        // Explicit CLI flags override config.json
        let override_target = resolve_target_with_paths(
            "127.0.0.1",
            9999,
            Some("cli-secret"),
            false,
            Some(&cfg_path),
            Some(&tok_path),
            &local_tok,
        );
        assert_eq!(override_target.port, 9999);
        assert_eq!(override_target.token.as_deref(), Some("cli-secret"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_target_falls_back_to_token_file_and_respects_no_auth() {
        let dir = unique_temp_dir("fallback");
        let missing_cfg = dir.join("missing.json");
        let missing_cfg_tok = dir.join("missing.tok");
        let local_tok = dir.join(".mcp_token");
        fs::write(&local_tok, "  file-token-123 \n").unwrap();

        let target = resolve_target_with_paths(
            "127.0.0.1",
            DEFAULT_NODE_PORT,
            None,
            false,
            Some(&missing_cfg),
            Some(&missing_cfg_tok),
            &local_tok,
        );
        assert_eq!(target.port, DEFAULT_NODE_PORT);
        assert_eq!(target.token.as_deref(), Some("file-token-123"));
        assert!(!target.no_auth);

        let no_auth_target = resolve_target_with_paths(
            "127.0.0.1",
            DEFAULT_NODE_PORT,
            None,
            true,
            Some(&missing_cfg),
            Some(&missing_cfg_tok),
            &local_tok,
        );
        assert!(no_auth_target.no_auth);
        assert_eq!(no_auth_target.token, None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn isolation_arg_maps_to_expected_sandbox_flags() {
        assert_eq!(IsolationArg::Off.to_flags(), (false, false));
        assert_eq!(IsolationArg::Strict.to_flags(), (true, false));
        assert_eq!(IsolationArg::On.to_flags(), (true, false));
        assert_eq!(IsolationArg::WithNetwork.to_flags(), (true, true));
    }

    #[test]
    fn access_mode_and_toggle_helpers_match_expected_values() {
        assert_eq!(AccessModeArg::ReadOnly.as_str(), "read_only");
        assert_eq!(AccessModeArg::Full.as_str(), "full");
        assert!(ToggleArg::On.is_enabled());
        assert!(!ToggleArg::Off.is_enabled());
    }
}
