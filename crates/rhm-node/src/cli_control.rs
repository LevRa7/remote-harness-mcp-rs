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
    Tui {
        /// UI language override (`en` or `ru`).
        #[arg(long, value_enum)]
        lang: Option<LangArg>,
    },
    /// Manage Orchestrator Mode on the running local node.
    Orchestrator {
        #[command(subcommand)]
        action: OrchestratorAction,
    },
    /// Manage optional 2FA password protection on the running local node.
    Password {
        #[command(subcommand)]
        action: PasswordAction,
    },
    /// Explicitly start the standalone MCP node server.
    Start,
}

/// Subcommands for `rhm password`.
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum PasswordAction {
    /// Show whether 2FA password protection is enabled or disabled.
    Status {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Set or update the 2FA password on the running local node.
    Set {
        /// New 2FA password.
        password: String,
    },
    /// Disable 2FA password protection on the running local node.
    #[command(aliases = ["off", "disable"])]
    Clear,
}

/// Subcommands for `rhm orchestrator`.
#[derive(Debug, Clone, Subcommand, PartialEq, Eq)]
pub enum OrchestratorAction {
    /// Show Orchestrator Mode status and summary.
    Status {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Enable Orchestrator Mode on the running local node.
    #[command(alias = "enable")]
    On,
    /// Disable Orchestrator Mode on the running local node.
    #[command(alias = "disable")]
    Off,
    /// Enable or disable a specific CLI harness by ID.
    Harness {
        /// Harness ID (e.g. `opencode`, `codex`, `claude`).
        id: String,
        /// Desired harness state (`on`/`off`, `enable`/`disable`, `true`/`false`).
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Scan for installed CLI harnesses on the local node.
    Scan {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List configured CLI harnesses and API endpoints.
    List {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List recent Orchestrator subagent runs/tasks.
    Tasks {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Cancel an active Orchestrator subagent run.
    Cancel {
        /// Run ID to cancel.
        run_id: String,
    },
    /// Set the maximum number of concurrent Orchestrator subagent runs.
    Parallel {
        /// Maximum number of parallel subagent runs (1..=8).
        max_parallel: usize,
    },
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
    #[value(name = "on", aliases = ["enable", "true"])]
    On,
    #[value(name = "off", aliases = ["disable", "false"])]
    Off,
}

impl ToggleArg {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum LangArg {
    #[value(name = "en")]
    En,
    #[value(name = "ru")]
    Ru,
}

impl LangArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ru => "ru",
        }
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

const RUNTIME_INFO_FILENAME: &str = "runtime.json";

/// Subset of the node's `runtime.json` needed to follow an AddrInUse port fallback.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RuntimeInfoFile {
    bound_port: u16,
    port_drifted: bool,
    pid: u32,
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;

    extern "system" {
        fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut c_void;
        fn GetExitCodeProcess(hProcess: *mut c_void, lpExitCode: *mut u32) -> i32;
        fn CloseHandle(hObject: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    // SAFETY: `OpenProcess`, `GetExitCodeProcess`, `CloseHandle`, and
    // `GetLastError` are standard Win32 kernel32 functions; `exit_code` is
    // valid stack storage and `handle` is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    use std::os::raw::c_int;

    const EPERM: i32 = 1;

    extern "C" {
        fn kill(pid: c_int, sig: c_int) -> c_int;
    }

    let Ok(pid) = c_int::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 performs an existence/permission check without sending
    // any signal to the target process.
    let rc = unsafe { kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
}

#[cfg(not(any(windows, unix)))]
fn is_process_alive(_pid: u32) -> bool {
    true
}

/// Path used by `rhm-node` for `runtime.json`: an explicit `RHM_CONFIG_DIR`
/// wins, otherwise the shared per-user config directory.
fn runtime_info_path() -> PathBuf {
    if let Ok(explicit_dir) = std::env::var("RHM_CONFIG_DIR") {
        let trimmed = explicit_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(RUNTIME_INFO_FILENAME);
        }
    }
    rhm_core::policy::default_config_dir().join(RUNTIME_INFO_FILENAME)
}

fn runtime_drifted_bound_port(path: &Path) -> Option<u16> {
    let raw = fs::read_to_string(path).ok()?;
    let info = serde_json::from_str::<RuntimeInfoFile>(&raw).ok()?;
    if !info.port_drifted || info.bound_port == 0 {
        return None;
    }
    if info.pid > 0 && !is_process_alive(info.pid) {
        return None;
    }
    Some(info.bound_port)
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
    // When `--port` was left at its default, prefer the actual bound port from
    // a running node that fell back after an AddrInUse collision.
    let port = if port == DEFAULT_NODE_PORT {
        runtime_drifted_bound_port(&runtime_info_path()).unwrap_or(port)
    } else {
        port
    };
    let config_dir = default_config_dir();
    let config_path = config_dir.as_ref().map(|dir| dir.join("config.json"));
    let config_token_path = config_dir.as_ref().map(|dir| dir.join(".mcp_token"));
    let explicit_file_token = if token.is_none() && token_file != Path::new("./.mcp_token") {
        read_non_empty_file(token_file)
    } else {
        None
    };
    let effective_token = token.or(explicit_file_token.as_deref());
    resolve_target_with_paths(
        host,
        port,
        effective_token,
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
        .no_proxy()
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
        Commands::Tui { lang } => {
            if let Some(lang) = lang {
                std::env::set_var("RHM_LANG", lang.as_str());
            }
            crate::tui::run_tui(target).await
        }
        Commands::Orchestrator { action } => run_orchestrator_command(action, target).await,
        Commands::Password { action } => run_password_command(action, target).await,
        Commands::Start => {
            bail!("`rhm start` must be handled by the server entrypoint")
        }
    }
}

async fn run_password_command(action: &PasswordAction, target: &ControlTarget) -> Result<()> {
    match action {
        PasswordAction::Status { json } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "two_factor",
                    "op": "status",
                }),
            )
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let enabled = result
                    .get("enabled")
                    .or_else(|| result.get("two_factor_enabled"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                println!(
                    "2FA password protection: {}",
                    if enabled { "enabled" } else { "disabled" }
                );
            }
            Ok(())
        }
        PasswordAction::Set { password } => {
            call_node_control(
                target,
                json!({
                    "action": "two_factor",
                    "op": "set",
                    "password": password,
                }),
            )
            .await?;
            println!("2FA password protection enabled.");
            Ok(())
        }
        PasswordAction::Clear => {
            call_node_control(
                target,
                json!({
                    "action": "two_factor",
                    "op": "clear",
                }),
            )
            .await?;
            println!("2FA password protection disabled.");
            Ok(())
        }
    }
}

async fn run_orchestrator_command(
    action: &OrchestratorAction,
    target: &ControlTarget,
) -> Result<()> {
    match action {
        OrchestratorAction::Status { json } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "status",
                }),
            )
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let enabled = result
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cli_count = result
                    .get("cli_harnesses")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let api_count = result
                    .get("api_endpoints")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let active_runs = result
                    .get("runs")
                    .and_then(|r| r.get("active"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let total_runs = result
                    .get("runs")
                    .and_then(|r| r.get("total"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!("Orchestrator: {}", if enabled { "ON" } else { "OFF" });
                if let Some(max_parallel) = result.get("max_parallel_runs").and_then(Value::as_u64)
                {
                    println!("Max parallel:  {max_parallel}");
                }
                println!("CLI harnesses: {cli_count}");
                println!("API endpoints: {api_count}");
                println!("Runs:          {active_runs} active / {total_runs} total");
            }
            Ok(())
        }
        OrchestratorAction::On => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "set_enabled",
                    "enabled": true,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        OrchestratorAction::Off => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "set_enabled",
                    "enabled": false,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        OrchestratorAction::Harness { id, state } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "update_harness",
                    "id": id,
                    "enabled": state.is_enabled(),
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        OrchestratorAction::Scan { json } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "scan",
                }),
            )
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                print_control_result(&result);
            }
            Ok(())
        }
        OrchestratorAction::List { json } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "list",
                }),
            )
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let harnesses = result
                    .get("cli_harnesses")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let endpoints = result
                    .get("api_endpoints")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("CLI harnesses ({}):", harnesses.len());
                for h in &harnesses {
                    let id = h.get("id").and_then(Value::as_str).unwrap_or("?");
                    let detected = h.get("detected").and_then(Value::as_bool).unwrap_or(false);
                    let enabled = h.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                    println!("  - {id} (detected={detected}, enabled={enabled})");
                }
                println!("API endpoints ({}):", endpoints.len());
                for e in &endpoints {
                    let id = e.get("id").and_then(Value::as_str).unwrap_or("?");
                    let enabled = e.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                    let base_url = e.get("base_url").and_then(Value::as_str).unwrap_or("");
                    println!("  - {id} (enabled={enabled}, url={base_url})");
                }
            }
            Ok(())
        }
        OrchestratorAction::Tasks { json } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "tasks",
                }),
            )
            .await?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let runs = result
                    .get("runs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("Orchestrator tasks ({}):", runs.len());
                for run in &runs {
                    let id = orchestrator_run_id(run);
                    let status = run.get("status").and_then(Value::as_str).unwrap_or("?");
                    let target_id = run.get("target_id").and_then(Value::as_str).unwrap_or("?");
                    println!("  - {id} [{status}] ({target_id})");
                }
            }
            Ok(())
        }
        OrchestratorAction::Cancel { run_id } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "cancel",
                    "run_id": run_id,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
        }
        OrchestratorAction::Parallel { max_parallel } => {
            let result = call_node_control(
                target,
                json!({
                    "action": "orchestrator",
                    "op": "set_settings",
                    "max_parallel_runs": max_parallel,
                }),
            )
            .await?;
            print_control_result(&result);
            Ok(())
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

/// Mask a bearer token for human-readable terminal output.
fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() >= 12 {
        let first: String = chars.iter().take(4).collect();
        let last: String = chars.iter().skip(chars.len() - 4).collect();
        format!("{first}...{last}")
    } else {
        "****".to_string()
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
            println!(
                "Token:    {} (masked; use --json for full token)",
                mask_token(tok)
            );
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
                "authentication failed (HTTP {local_status}) at {local_url} — pass --token <TOKEN> or verify config.json / .mcp_token"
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

/// Resolve the display identifier for an orchestrator run.
///
/// Recent nodes expose `run_id`; older nodes (and task-list responses) use
/// `id`. Prefer `run_id` without discarding a valid legacy `id`.
fn orchestrator_run_id(run: &Value) -> &str {
    run.get("run_id")
        .and_then(Value::as_str)
        .or_else(|| run.get("id").and_then(Value::as_str))
        .unwrap_or("?")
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
    fn mask_token_hides_the_middle_of_long_tokens() {
        assert_eq!(mask_token("abcdefghijkl"), "abcd...ijkl");
        assert_eq!(mask_token("abcdefghijklmnop"), "abcd...mnop");
        assert_eq!(mask_token("short"), "****");
        assert_eq!(mask_token(""), "****");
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

    #[test]
    fn orchestrator_cli_subcommands_parse_cleanly() {
        use clap::Parser;

        #[derive(Debug, Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: Commands,
        }

        let cases = [
            (
                vec!["rhm", "orchestrator", "status"],
                OrchestratorAction::Status { json: false },
            ),
            (
                vec!["rhm", "orchestrator", "status", "--json"],
                OrchestratorAction::Status { json: true },
            ),
            (vec!["rhm", "orchestrator", "on"], OrchestratorAction::On),
            (
                vec!["rhm", "orchestrator", "enable"],
                OrchestratorAction::On,
            ),
            (vec!["rhm", "orchestrator", "off"], OrchestratorAction::Off),
            (
                vec!["rhm", "orchestrator", "disable"],
                OrchestratorAction::Off,
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "on"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::On,
                },
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "enable"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::On,
                },
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "true"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::On,
                },
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "off"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::Off,
                },
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "disable"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::Off,
                },
            ),
            (
                vec!["rhm", "orchestrator", "harness", "opencode", "false"],
                OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::Off,
                },
            ),
            (
                vec!["rhm", "orchestrator", "scan"],
                OrchestratorAction::Scan { json: false },
            ),
            (
                vec!["rhm", "orchestrator", "scan", "--json"],
                OrchestratorAction::Scan { json: true },
            ),
            (
                vec!["rhm", "orchestrator", "list"],
                OrchestratorAction::List { json: false },
            ),
            (
                vec!["rhm", "orchestrator", "list", "--json"],
                OrchestratorAction::List { json: true },
            ),
            (
                vec!["rhm", "orchestrator", "tasks"],
                OrchestratorAction::Tasks { json: false },
            ),
            (
                vec!["rhm", "orchestrator", "tasks", "--json"],
                OrchestratorAction::Tasks { json: true },
            ),
            (
                vec!["rhm", "orchestrator", "cancel", "run-abc-123"],
                OrchestratorAction::Cancel {
                    run_id: "run-abc-123".to_string(),
                },
            ),
            (
                vec!["rhm", "orchestrator", "parallel", "4"],
                OrchestratorAction::Parallel { max_parallel: 4 },
            ),
        ];

        for (argv, expected) in cases {
            let parsed = TestCli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            assert_eq!(
                parsed.cmd,
                Commands::Orchestrator { action: expected },
                "mismatch for {argv:?}"
            );
        }

        let tui_default = TestCli::try_parse_from(["rhm", "tui"]).expect("parse tui");
        assert_eq!(tui_default.cmd, Commands::Tui { lang: None });

        let tui_ru =
            TestCli::try_parse_from(["rhm", "tui", "--lang", "ru"]).expect("parse tui --lang ru");
        assert_eq!(
            tui_ru.cmd,
            Commands::Tui {
                lang: Some(LangArg::Ru)
            }
        );

        let tui_en =
            TestCli::try_parse_from(["rhm", "tui", "--lang", "en"]).expect("parse tui --lang en");
        assert_eq!(
            tui_en.cmd,
            Commands::Tui {
                lang: Some(LangArg::En)
            }
        );
    }

    #[test]
    fn orchestrator_run_id_prefers_run_id_and_falls_back_to_id() {
        assert_eq!(
            orchestrator_run_id(&json!({"run_id": "run-new", "id": "legacy"})),
            "run-new"
        );
        assert_eq!(
            orchestrator_run_id(&json!({"id": "legacy-id", "status": "running"})),
            "legacy-id"
        );
        assert_eq!(
            orchestrator_run_id(&json!({"run_id": null, "id": "legacy-id", "status": "running"})),
            "legacy-id"
        );
        assert_eq!(orchestrator_run_id(&json!({"status": "running"})), "?");
        assert_eq!(orchestrator_run_id(&json!({"run_id": 42})), "?");
    }

    #[test]
    fn password_cli_subcommands_parse_cleanly() {
        use clap::Parser;

        #[derive(Debug, Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: Commands,
        }

        let cases = [
            (
                vec!["rhm", "password", "status"],
                PasswordAction::Status { json: false },
            ),
            (
                vec!["rhm", "password", "status", "--json"],
                PasswordAction::Status { json: true },
            ),
            (
                vec!["rhm", "password", "set", "secret123"],
                PasswordAction::Set {
                    password: "secret123".to_string(),
                },
            ),
            (vec!["rhm", "password", "clear"], PasswordAction::Clear),
            (vec!["rhm", "password", "off"], PasswordAction::Clear),
            (vec!["rhm", "password", "disable"], PasswordAction::Clear),
        ];

        for (argv, expected) in cases {
            let parsed = TestCli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("failed to parse {argv:?}: {e}"));
            assert_eq!(
                parsed.cmd,
                Commands::Password { action: expected },
                "mismatch for {argv:?}"
            );
        }
    }

    #[test]
    fn runtime_drifted_bound_port_ignores_stale_dead_pid_and_accepts_live_pid() {
        let dir = unique_temp_dir("runtime-pid");
        let runtime_path = dir.join(RUNTIME_INFO_FILENAME);

        // Live PID (current process) with port_drifted=true -> returns bound_port.
        fs::write(
            &runtime_path,
            format!(
                r#"{{"bound_port": 19876, "port_drifted": true, "pid": {}}}"#,
                std::process::id()
            ),
        )
        .unwrap();
        assert_eq!(runtime_drifted_bound_port(&runtime_path), Some(19876));

        // port_drifted=false -> ignored even with live PID.
        fs::write(
            &runtime_path,
            format!(
                r#"{{"bound_port": 19876, "port_drifted": false, "pid": {}}}"#,
                std::process::id()
            ),
        )
        .unwrap();
        assert_eq!(runtime_drifted_bound_port(&runtime_path), None);

        // Dead PID (spawn a quick child, wait for exit, drop handle) -> ignored.
        let mut child = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn exited helper");
        let dead_pid = child.id();
        let _ = child.wait();
        drop(child);

        fs::write(
            &runtime_path,
            format!(r#"{{"bound_port": 19876, "port_drifted": true, "pid": {dead_pid}}}"#),
        )
        .unwrap();
        assert_eq!(runtime_drifted_bound_port(&runtime_path), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
