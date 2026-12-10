//! Standalone exposure setup for `rhm-node`.
//!
//! This module implements the two intentionally supported ways to expose a
//! loopback-bound node:
//!
//! * Tailscale Funnel (`tailscale funnel`), and
//! * a Cloudflare Tunnel with **no authentication** (Quick or Named tunnel).
//!
//! There is deliberately no VPS gateway/bridge code here. Both helpers are
//! side-effect free when `dry_run` is true: they only report the binary they
//! found, the commands that would run, the generated configuration and the
//! ready-to-paste MCP client snippets.
//!
//! The GitHub release helpers are kept in the same module because a standalone
//! single binary also needs a compact version check and checksum parsing without
//! pulling in an HTTP or semver crate.

#![allow(dead_code)]

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The node always listens on loopback; a Funnel or Tunnel terminates TLS and
/// proxies to this address.
pub const DEFAULT_LOCAL_HOST: &str = "127.0.0.1";
/// The streamable-HTTP MCP endpoint exposed by `rhm-node`.
pub const MCP_PATH: &str = "/mcp";
/// The client configuration key used by the generated snippets.
pub const MCP_SERVER_KEY: &str = "remote-harness";
/// Shown by a Quick Tunnel dry run because Cloudflare assigns the random host at
/// runtime.
pub const QUICK_TUNNEL_PLACEHOLDER: &str = "https://<quick-tunnel>.trycloudflare.com/mcp";
/// Shown by a Tailscale dry run when neither `hostname` nor a local Tailscale
/// status response can provide the public name.
pub const TAILSCALE_PLACEHOLDER: &str = "https://<tailscale-dns-name>/mcp";

const QUICK_TUNNEL_TIMEOUT: Duration = Duration::from_secs(30);
const QUICK_TUNNEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Public setup model
// ---------------------------------------------------------------------------

/// The only two exposure modes supported by the standalone Rust node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExposureMode {
    TailscaleFunnel,
    CloudflareNoAuth,
}

impl fmt::Display for ExposureMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TailscaleFunnel => formatter.write_str("tailscale_funnel"),
            Self::CloudflareNoAuth => formatter.write_str("cloudflare_no_auth"),
        }
    }
}

/// Inputs shared by both setup helpers.
///
/// `hostname` is optional: it is the public hostname for a Named Cloudflare
/// Tunnel, and an optional override for the Tailscale DNS name. `token` is kept
/// in the model for callers that share one options type, but it is intentionally
/// not added to either endpoint because both supported modes are auth-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupOptions {
    pub mode: ExposureMode,
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub hostname: Option<String>,
}

impl SetupOptions {
    pub fn new(mode: ExposureMode, host: impl Into<String>, port: u16) -> Self {
        Self {
            mode,
            host: host.into(),
            port,
            token: None,
            hostname: None,
        }
    }

    /// Options with the public hostname filled in (Named Cloudflare Tunnel or a
    /// Tailscale DNS override).
    pub fn with_hostname(mut self, hostname: impl Into<String>) -> Self {
        self.hostname = Some(hostname.into());
        self
    }

    /// Keep a token in the shared options model. It is never sent to a client:
    /// the generated configurations are deliberately no-auth.
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    pub fn local_url(&self) -> String {
        format!("http://{DEFAULT_LOCAL_HOST}:{}", self.port)
    }
}

/// A fully descriptive setup result, suitable for printing as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupReport {
    pub mode: ExposureMode,
    pub dry_run: bool,
    /// Absolute path of the detected executable, or `None` when it is missing.
    pub binary: Option<String>,
    /// Read-only probe commands (for example `tailscale status --json`).
    pub checks: Vec<String>,
    /// Setup commands, in execution order. These are the exact display forms;
    /// real execution uses the detected binary path and argument vectors.
    pub commands: Vec<String>,
    pub endpoint_url: String,
    /// The command that starts the local node before/behind the tunnel.
    pub launch_command: String,
    /// A generic config accepted by clients that use `mcpServers`.
    pub client_config: Value,
    /// Per-client Claude, Gemini and ChatGPT snippets.
    pub client_configs: Value,
    /// Content of the generated Cloudflare Named Tunnel `config.yml`.
    pub config_yml: Option<String>,
    /// Path where `config_yml` is (or would be) written.
    pub config_path: Option<String>,
    pub warnings: Vec<String>,
    /// True when a process was actually started or a mutation was performed.
    pub executed: bool,
    /// PID of a long-running background Quick/Named tunnel process, if any.
    pub pid: Option<u32>,
}

/// Dispatch to the helper selected by [`SetupOptions::mode`].
pub fn setup(options: &SetupOptions, dry_run: bool) -> Result<SetupReport> {
    match options.mode {
        ExposureMode::TailscaleFunnel => setup_tailscale_funnel(options, dry_run),
        ExposureMode::CloudflareNoAuth => setup_cloudflare_no_auth(options, dry_run),
    }
}

// ---------------------------------------------------------------------------
// Tailscale Funnel
// ---------------------------------------------------------------------------

/// Plan or start a Tailscale Funnel for the local node.
///
/// The public name normally comes from `tailscale status --json` (`Self.DNSName`,
/// or the legacy lowercase/top-level variants). Supplying `hostname` in the
/// options bypasses that probe, which is useful for unattended/dry-run setup.
pub fn setup_tailscale_funnel(options: &SetupOptions, dry_run: bool) -> Result<SetupReport> {
    require_mode(options, ExposureMode::TailscaleFunnel)?;
    validate_port(options.port)?;

    let mut warnings = common_warnings(options);
    let binary = find_binary("tailscale");
    if binary.is_none() {
        if dry_run {
            warnings.push(
                "tailscale was not found on PATH; the dry run uses the supplied hostname or a \
                 placeholder. Install Tailscale from https://tailscale.com/download before a \
                 real setup."
                    .to_string(),
            );
        } else {
            bail!(
                "tailscale was not found on PATH. Install Tailscale from \
                 https://tailscale.com/download and run `tailscale up` first."
            );
        }
    }

    let explicit_hostname = options
        .hostname
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_hostname)
        .transpose()?;

    let mut checks = Vec::new();
    let mut dns_name = explicit_hostname;
    if dns_name.is_none() {
        let status_command = "tailscale status --json".to_string();
        checks.push(status_command);
        if let Some(path) = binary.as_deref() {
            match query_tailscale_dns_name(path) {
                Ok(found) => dns_name = Some(found),
                Err(error) if dry_run => {
                    warnings.push(format!(
                        "could not read the Tailscale DNS name during the dry run; using a \
                         placeholder: {error:#}"
                    ));
                }
                Err(error) => {
                    return Err(anyhow!("tailscale status --json failed: {error:#}"));
                }
            }
        }
    }

    let planned_endpoint = match dns_name.as_deref() {
        Some(name) => format!("https://{name}{MCP_PATH}"),
        None => {
            warnings.push(
                "no Tailscale DNS name is available yet; the endpoint below is a placeholder. \
                 Run `tailscale status --json` after signing in and re-run the setup."
                    .to_string(),
            );
            TAILSCALE_PLACEHOLDER.to_string()
        }
    };

    let funnel_command = tailscale_funnel_command(options.port);
    let launch_command = rhm_node_launch_command(options.port);
    let (client_config, client_configs) = build_client_configs(&planned_endpoint);

    if !dry_run {
        let path = binary
            .as_deref()
            .ok_or_else(|| anyhow!("tailscale disappeared from PATH during setup"))?;
        let target = format!("http://{DEFAULT_LOCAL_HOST}:{}", options.port);
        run_capture(path, &["funnel", "--bg", target.as_str()])
            .context("failed to start `tailscale funnel`")?;
    }

    Ok(SetupReport {
        mode: options.mode,
        dry_run,
        binary: binary.map(|path| path_string(&path)),
        checks,
        commands: vec![funnel_command],
        endpoint_url: planned_endpoint,
        launch_command,
        client_config,
        client_configs,
        config_yml: None,
        config_path: None,
        warnings,
        executed: !dry_run,
        pid: None,
    })
}

/// The exact `tailscale funnel` command for a loopback node port.
pub fn tailscale_funnel_command(port: u16) -> String {
    let target = format!("http://{DEFAULT_LOCAL_HOST}:{port}");
    format_command("tailscale", &["funnel", "--bg", target.as_str()])
}

/// Parse `DNSName` from `tailscale status --json` output.
///
/// Modern Tailscale releases use `Self.DNSName`; older/local builds may use
/// `self` or a top-level `DNSName`. A trailing dot is stripped because the MCP
/// endpoint uses the normal hostname form.
pub fn parse_tailscale_dns_name(status_json: &str) -> Result<String> {
    let status: Value =
        serde_json::from_str(status_json).context("tailscale status was not valid JSON")?;
    let dns_name = status
        .get("Self")
        .and_then(dns_name_from_value)
        .or_else(|| status.get("self").and_then(dns_name_from_value))
        .or_else(|| dns_name_from_value(&status))
        .map(str::trim)
        .map(|value| value.trim_end_matches('.'))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            anyhow!("tailscale status did not contain Self.DNSName (is `tailscale up` complete?)")
        })?;

    if dns_name.contains(char::is_whitespace) || dns_name.contains('/') || dns_name.contains('\\') {
        bail!("tailscale status returned an invalid DNS name: {dns_name}");
    }
    Ok(dns_name.to_string())
}

fn dns_name_from_value(value: &Value) -> Option<&str> {
    value
        .get("DNSName")
        .or_else(|| value.get("DnsName"))
        .or_else(|| value.get("dnsName"))
        .and_then(Value::as_str)
}

fn query_tailscale_dns_name(binary: &Path) -> Result<String> {
    let output = run_capture(binary, &["status", "--json"])?;
    parse_tailscale_dns_name(&output)
}

// ---------------------------------------------------------------------------
// Cloudflare Tunnel (no auth)
// ---------------------------------------------------------------------------

/// Plan or start a Cloudflare Tunnel without Cloudflare Access or OAuth.
///
/// With no `hostname`, a Quick Tunnel is used and Cloudflare allocates a random
/// `*.trycloudflare.com` hostname. With a `hostname`, a Named Tunnel `config.yml`
/// is rendered (and, outside a dry run, written) and `cloudflared tunnel run` is
/// started in the background.
pub fn setup_cloudflare_no_auth(options: &SetupOptions, dry_run: bool) -> Result<SetupReport> {
    require_mode(options, ExposureMode::CloudflareNoAuth)?;
    validate_port(options.port)?;

    let mut warnings = common_warnings(options);
    let binary = find_binary("cloudflared");
    if binary.is_none() {
        if dry_run {
            warnings.push(
                "cloudflared was not found on PATH; the dry run shows the plan only. Install it \
                 with `winget install Cloudflare.cloudflared`, `brew install cloudflared`, or \
                 from https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/."
                    .to_string(),
            );
        } else {
            bail!(
                "cloudflared was not found on PATH. Install it with `winget install \
                 Cloudflare.cloudflared`, `brew install cloudflared`, or from \
                 https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/."
            );
        }
    }

    let launch_command = rhm_node_launch_command(options.port);
    let hostname = options
        .hostname
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_hostname)
        .transpose()?;

    let mut config_yml = None;
    let mut config_path = None;
    let mut commands = Vec::new();
    let endpoint_url;
    let mut pid = None;

    if let Some(hostname) = hostname {
        let tunnel_name = named_tunnel_name(options.port);
        let config = cloudflared_config_path(options.port);
        let (credentials, expected_credentials) =
            resolve_named_tunnel_credentials(binary.as_deref(), &tunnel_name);
        let credentials_path = credentials.as_deref().unwrap_or(&expected_credentials);
        let rendered = render_named_tunnel_config(
            &tunnel_name,
            &path_for_yaml(credentials_path),
            &hostname,
            options.port,
        );
        let config_display = path_string(&config);
        commands.push(format_command(
            "cloudflared",
            &[
                "tunnel",
                "--config",
                config_display.as_str(),
                "run",
                tunnel_name.as_str(),
            ],
        ));

        endpoint_url = format!("https://{hostname}{MCP_PATH}");
        config_path = Some(config_display);
        config_yml = Some(rendered.clone());

        if !dry_run {
            let program = binary
                .as_deref()
                .ok_or_else(|| anyhow!("cloudflared disappeared from PATH during setup"))?;
            let credentials = credentials.ok_or_else(|| {
                anyhow!(
                    "could not locate Cloudflare Tunnel credentials for {tunnel_name}; expected \
                     {}. Run `cloudflared tunnel login`, then `cloudflared tunnel create \
                     {tunnel_name}` and retry.",
                    expected_credentials.display()
                )
            })?;
            if let Some(parent) = config.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            fs::write(&config, rendered.as_bytes())
                .with_context(|| format!("failed to write {}", config.display()))?;

            let log_path = cloudflared_log_path(options.port, "named");
            let args = vec![
                "tunnel".to_string(),
                "--config".to_string(),
                path_string(&config),
                "run".to_string(),
                tunnel_name,
            ];
            pid = Some(spawn_daemon(program, &args, &log_path)?);
            warnings.push(format!(
                "cloudflared output is logged to {}",
                log_path.display()
            ));
            warnings.push(format!(
                "using Cloudflare Tunnel credentials from {}",
                credentials.display()
            ));
        } else if credentials.is_none() {
            warnings.push(format!(
                "Cloudflare credentials for {tunnel_name} were not found; expected {}. Run \
                 `cloudflared tunnel login` and `cloudflared tunnel create {tunnel_name}` before a \
                 real setup.",
                expected_credentials.display()
            ));
        }
    } else {
        let quick_command = cloudflare_quick_tunnel_command(options.port);
        commands.push(quick_command);

        if dry_run {
            endpoint_url = QUICK_TUNNEL_PLACEHOLDER.to_string();
            warnings.push(
                "Cloudflare assigns a random *.trycloudflare.com hostname to a Quick Tunnel. The \
                 endpoint and client snippets below are placeholders during a dry run; a real run \
                 waits for the assigned URL."
                    .to_string(),
            );
        } else {
            let program = binary
                .as_deref()
                .ok_or_else(|| anyhow!("cloudflared disappeared from PATH during setup"))?;
            let log_path = cloudflared_log_path(options.port, "quick");
            let (child_pid, public_url) = spawn_quick_tunnel(program, options.port, &log_path)?;
            pid = Some(child_pid);
            endpoint_url = ensure_mcp_path(&public_url);
            warnings.push(format!(
                "cloudflared output is logged to {}",
                log_path.display()
            ));
        }
    }

    let (client_config, client_configs) = build_client_configs(&endpoint_url);

    Ok(SetupReport {
        mode: options.mode,
        dry_run,
        binary: binary.map(|path| path_string(&path)),
        checks: Vec::new(),
        commands,
        endpoint_url,
        launch_command,
        client_config,
        client_configs,
        config_yml,
        config_path,
        warnings,
        executed: !dry_run,
        pid,
    })
}

/// The exact Quick Tunnel command. `--no-autoupdate` is intentional: setup must
/// not mutate the installed binary halfway through a tunnel.
pub fn cloudflare_quick_tunnel_command(port: u16) -> String {
    let target = format!("http://{DEFAULT_LOCAL_HOST}:{port}");
    format_command(
        "cloudflared",
        &["tunnel", "--url", target.as_str(), "--no-autoupdate"],
    )
}

/// The exact no-auth launch command for the local node.
pub fn rhm_node_launch_command(port: u16) -> String {
    format!("rhm-node --host {DEFAULT_LOCAL_HOST} --port {port} --no-auth")
}

/// The stable name used for the generated Named Tunnel and its credentials file.
pub fn named_tunnel_name(port: u16) -> String {
    format!("rhm-node-{port}")
}

/// A Cloudflare tunnel UUID is safe to use as a filename component only when it
/// contains hex digits and separators; reject anything that could escape the
/// credentials directory.
fn is_safe_tunnel_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
}

/// Parse the UUID of `name` from `cloudflared tunnel list --output json`.
///
/// cloudflared emits a top-level array of tunnels; a few wrappers use
/// `{"tunnels": [...]}` or `{"result": [...]}`. IDs are validated before they
/// are used as `<UUID>.json` path components.
pub fn parse_tunnel_id_from_list(output: &str, name: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(output).ok()?;
    let tunnels = payload
        .as_array()
        .or_else(|| payload.get("tunnels").and_then(Value::as_array))
        .or_else(|| payload.get("result").and_then(Value::as_array))?;

    tunnels.iter().find_map(|tunnel| {
        let tunnel_name = tunnel.get("name").and_then(Value::as_str)?;
        if tunnel_name != name {
            return None;
        }
        let id = tunnel
            .get("id")
            .or_else(|| tunnel.get("uuid"))
            .and_then(Value::as_str)?;
        is_safe_tunnel_id(id).then(|| id.to_string())
    })
}

/// Locate an existing `<TUNNEL-UUID>.json` credentials file in `home`.
///
/// Resolution first checks the UUID reported by `cloudflared tunnel list`, then
/// falls back to inspecting the JSON credentials files themselves (`TunnelID` /
/// `TunnelName`). It never assumes the file is named after the tunnel name.
fn find_named_tunnel_credentials(
    home: &Path,
    tunnel_name: &str,
    tunnel_id: Option<&str>,
) -> Option<PathBuf> {
    let mut matches = Vec::new();
    for entry in fs::read_dir(home).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }

        if let Some(id) = tunnel_id {
            let matches_id_filename = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case(id));
            if matches_id_filename {
                return Some(path);
            }
        }

        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(credentials) = serde_json::from_str::<Value>(&contents) else {
            continue;
        };
        let matches_name = credentials
            .get("TunnelName")
            .or_else(|| credentials.get("tunnel_name"))
            .and_then(Value::as_str)
            == Some(tunnel_name);
        let matches_id = tunnel_id.is_some_and(|id| {
            credentials
                .get("TunnelID")
                .or_else(|| credentials.get("tunnel_id"))
                .and_then(Value::as_str)
                == Some(id)
        });
        if matches_name || matches_id {
            matches.push(path);
        }
    }
    matches.sort();
    matches.into_iter().next()
}

/// Resolve the Named Tunnel credentials file and the path to report when none
/// exists yet.
///
/// Returns `(found_credentials, expected_credentials)`. The expected path is
/// `<cloudflared-home>/<TUNNEL-UUID>.json` when `cloudflared tunnel list` knows
/// the tunnel, or a clear placeholder otherwise.
fn resolve_named_tunnel_credentials(
    binary: Option<&Path>,
    tunnel_name: &str,
) -> (Option<PathBuf>, PathBuf) {
    let home = cloudflared_home();
    let tunnel_id = binary.and_then(|program| {
        run_capture(program, &["tunnel", "list", "--output", "json"])
            .ok()
            .and_then(|output| parse_tunnel_id_from_list(&output, tunnel_name))
    });
    let expected = tunnel_id
        .as_deref()
        .map(|id| home.join(format!("{id}.json")))
        .unwrap_or_else(|| home.join("<TUNNEL-UUID>.json"));
    let found = find_named_tunnel_credentials(&home, tunnel_name, tunnel_id.as_deref());
    (found, expected)
}

/// Render the Cloudflare Named Tunnel config.
///
/// The config contains only the tunnel, its credentials path and an ingress
/// mapping. It contains no Cloudflare Access application, no OAuth fields and no
/// catch-all service other than the conventional 404 response.
pub fn render_named_tunnel_config(
    tunnel_name: &str,
    credentials_file: &str,
    hostname: &str,
    port: u16,
) -> String {
    let credentials_file = yaml_quote(credentials_file);
    format!(
        "tunnel: {tunnel_name}\n\
         credentials-file: {credentials_file}\n\
         \n\
         ingress:\n\
         \x20 - hostname: {hostname}\n\
         \x20   service: http://{DEFAULT_LOCAL_HOST}:{port}\n\
         \x20 - service: http_status:404\n"
    )
}

/// Render a YAML double-quoted scalar. Windows paths, quotes, newlines and
/// control characters must not be able to break out of the `credentials-file`
/// value.
fn yaml_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            '\u{08}' => quoted.push_str("\\b"),
            '\u{0C}' => quoted.push_str("\\f"),
            character if character.is_control() => {
                if (character as u32) <= 0xFFFF {
                    quoted.push_str(&format!("\\u{:04x}", character as u32));
                } else {
                    quoted.push_str(&format!("\\U{:08x}", character as u32));
                }
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Directory holding cloudflared state. `CLOUDFLARED_HOME` is honored for tests
/// and for portable installations.
pub fn cloudflared_home() -> PathBuf {
    if let Some(home) = env::var_os("CLOUDFLARED_HOME") {
        return PathBuf::from(home);
    }
    home_dir()
        .map(|home| home.join(".cloudflared"))
        .unwrap_or_else(|| PathBuf::from(".cloudflared"))
}

/// Path of the generated, per-port Named Tunnel config. A per-port subdirectory
/// keeps this from overwriting a user's global `~/.cloudflared/config.yml`.
pub fn cloudflared_config_path(port: u16) -> PathBuf {
    cloudflared_home()
        .join(named_tunnel_name(port))
        .join("config.yml")
}

/// Extract the assigned `https://*.trycloudflare.com` URL from cloudflared output.
pub fn extract_quick_tunnel_url(output: &str) -> Option<String> {
    const MARKER: &str = "https://";
    const SUFFIX: &str = ".trycloudflare.com";
    let mut search_from = 0;

    while search_from < output.len() {
        let relative = output[search_from..].find(MARKER)?;
        let start = search_from + relative;
        let tail = &output[start..];
        let end = tail
            .find(|character: char| {
                character.is_whitespace()
                    || character.is_control()
                    || matches!(character, '"' | '\'' | '`' | ')' | ']' | '}')
            })
            .unwrap_or(tail.len());
        let candidate = tail[..end].trim_end_matches(['.', ',', ';', ':']);
        let authority = candidate[MARKER.len()..]
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        let lower = authority.to_ascii_lowercase();
        if lower.len() > SUFFIX.len() && lower.ends_with(SUFFIX) {
            return Some(format!("https://{authority}"));
        }
        search_from = start + MARKER.len();
    }
    None
}

// ---------------------------------------------------------------------------
// MCP client snippets
// ---------------------------------------------------------------------------

/// A generic MCP client configuration using the streamable-HTTP endpoint.
pub fn mcp_client_config(endpoint_url: &str) -> Value {
    json!({
        "mcpServers": {
            (MCP_SERVER_KEY): {
                "type": "http",
                "url": endpoint_url,
            }
        }
    })
}

/// Claude, Gemini and ChatGPT variants of the endpoint configuration.
///
/// Neither snippet adds an Authorization header: the supported Cloudflare mode
/// is intentionally no-auth and Tailscale Funnel does not add an MCP token
/// either.
pub fn client_config_snippets(endpoint_url: &str) -> Value {
    json!({
        "claude": {
            "mcpServers": {
                (MCP_SERVER_KEY): {
                    "type": "http",
                    "url": endpoint_url,
                }
            }
        },
        "gemini": {
            "mcpServers": {
                (MCP_SERVER_KEY): {
                    "httpUrl": endpoint_url,
                }
            }
        },
        "chatgpt": {
            "mcpServers": {
                (MCP_SERVER_KEY): {
                    "type": "streamable-http",
                    "url": endpoint_url,
                }
            }
        }
    })
}

fn build_client_configs(endpoint_url: &str) -> (Value, Value) {
    (
        mcp_client_config(endpoint_url),
        client_config_snippets(endpoint_url),
    )
}

// ---------------------------------------------------------------------------
// Release summary and checksums
// ---------------------------------------------------------------------------

/// A compact GitHub release descriptor. This is deliberately only the three
/// fields a client needs to link to or display a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub html_url: String,
}

/// The compact update-check response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSummary {
    pub current_version: String,
    pub latest: String,
    pub update_available: bool,
    pub release: ReleaseInfo,
}

/// A parsed semantic version. Build metadata is accepted and ignored for
/// comparison; pre-release identifiers are compared according to SemVer 2.0.0.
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

/// Parse GitHub Releases JSON into the compact update-check response.
///
/// Accepts either a single release object (the `/releases/latest` shape) or an
/// array (the `/releases` shape). Drafts and non-version tags are ignored. When
/// both exist, a stable release is preferred over a pre-release; if only
/// pre-releases are present, the newest one is used.
pub fn check_release_summary(current_version: &str, releases_json: &str) -> Result<ReleaseSummary> {
    let payload: Value = serde_json::from_str(releases_json)
        .context("GitHub releases response was not valid JSON")?;
    check_release_summary_value(current_version, &payload)
}

/// Value-based variant of [`check_release_summary`].
pub fn check_release_summary_value(
    current_version: &str,
    payload: &Value,
) -> Result<ReleaseSummary> {
    let current = parse_version(current_version)
        .ok_or_else(|| anyhow!("invalid current version: {current_version}"))?;

    let release_values: Vec<&Value> = match payload {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![payload],
        _ => bail!("GitHub releases response must be an object or an array"),
    };

    let mut candidates = Vec::new();
    for release in release_values {
        if release.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(tag) = release
            .get("tag_name")
            .or_else(|| release.get("tag"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
        else {
            continue;
        };
        let Some(version) = parse_version(tag) else {
            continue;
        };
        let prerelease = release
            .get("prerelease")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| version.is_prerelease());
        let html_url = release
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        candidates.push(CandidateRelease {
            tag: tag.to_string(),
            version_text: version.normalized(),
            version,
            html_url,
            prerelease,
        });
    }

    if candidates.is_empty() {
        bail!("GitHub releases JSON contained no parseable, non-draft release tag");
    }

    let chosen = candidates
        .iter()
        .filter(|candidate| !candidate.prerelease)
        .max_by(|left, right| left.version.cmp(&right.version))
        .or_else(|| {
            candidates
                .iter()
                .max_by(|left, right| left.version.cmp(&right.version))
        })
        .expect("candidates is non-empty");

    let update_available = chosen.version > current;
    Ok(ReleaseSummary {
        current_version: current.normalized(),
        latest: chosen.version_text.clone(),
        update_available,
        release: ReleaseInfo {
            tag: chosen.tag.clone(),
            version: chosen.version_text.clone(),
            html_url: chosen.html_url.clone(),
        },
    })
}

struct CandidateRelease {
    tag: String,
    version_text: String,
    version: Semver,
    html_url: String,
    prerelease: bool,
}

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

// ---------------------------------------------------------------------------
// Small platform/process helpers
// ---------------------------------------------------------------------------

/// Find an executable on `PATH` without spawning `which`/`where`.
///
/// On Windows, `PATHEXT` suffixes are tried (with `.EXE` as the conventional
/// fallback). On Unix, a regular file is accepted; the kernel will report an
/// execute-permission error if needed.
pub fn find_binary(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;

    #[cfg(windows)]
    let candidate_names = {
        let mut names = vec![name.to_string()];
        if Path::new(name).extension().is_none() {
            let path_ext =
                env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for extension in path_ext.split(';') {
                let extension = extension.trim();
                if !extension.is_empty() {
                    names.push(format!("{name}{extension}"));
                }
            }
        }
        names
    };

    #[cfg(not(windows))]
    let candidate_names = vec![name.to_string()];

    for directory in env::split_paths(&path) {
        for candidate_name in &candidate_names {
            let candidate = directory.join(candidate_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn require_mode(options: &SetupOptions, expected: ExposureMode) -> Result<()> {
    if options.mode != expected {
        bail!(
            "setup mode mismatch: options requested {}, but the {} helper was called",
            options.mode,
            expected
        );
    }
    Ok(())
}

fn validate_port(port: u16) -> Result<()> {
    if port == 0 {
        bail!("rhm-node port must be non-zero");
    }
    Ok(())
}

fn common_warnings(options: &SetupOptions) -> Vec<String> {
    let mut warnings = Vec::new();
    let host = options.host.trim();
    if !matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]") {
        warnings.push(format!(
            "options.host is `{}`, but the Funnel/Tunnel setup intentionally proxies to \
             {DEFAULT_LOCAL_HOST}:{}. Start rhm-node with `{}`.",
            options.host,
            options.port,
            rhm_node_launch_command(options.port)
        ));
    }
    if options.token.is_some() {
        warnings.push(
            "options.token is ignored: both supported exposure modes are intentionally no-auth, \
             so no token is added to the public endpoint or client config."
                .to_string(),
        );
    }
    warnings
}

fn normalize_hostname(raw: &str) -> Result<String> {
    let lower = raw.to_ascii_lowercase();
    let without_scheme = if lower.starts_with("https://") {
        &raw["https://".len()..]
    } else if lower.starts_with("http://") {
        &raw["http://".len()..]
    } else {
        raw
    };
    let hostname = without_scheme.trim_end_matches('/');
    if hostname.is_empty() {
        bail!("hostname must not be empty");
    }
    if hostname.contains("://")
        || hostname.contains('/')
        || hostname.contains('\\')
        || hostname.contains('?')
        || hostname.contains('#')
        || hostname.contains(':')
        || hostname.contains(char::is_whitespace)
    {
        bail!("invalid public hostname: {raw}");
    }
    let hostname = hostname.trim_end_matches('.');
    if hostname.is_empty() {
        bail!("invalid public hostname: {raw}");
    }
    if !hostname
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'))
    {
        bail!("invalid public hostname: {raw}");
    }
    Ok(hostname.to_string())
}

fn ensure_mcp_path(public_url: &str) -> String {
    let trimmed = public_url.trim_end_matches('/');
    if trimmed.ends_with(MCP_PATH) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{MCP_PATH}")
    }
}

fn format_command(program: &str, args: &[&str]) -> String {
    let mut command = quote_display_argument(program);
    for argument in args {
        command.push(' ');
        command.push_str(&quote_display_argument(argument));
    }
    command
}

fn quote_display_argument(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|character| character.is_whitespace() || matches!(character, '"' | '\''))
    {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn run_capture(program: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("failed to run {}", program.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{} {} failed ({}): {}",
            program.display(),
            args.join(" "),
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn spawn_daemon(program: &Path, args: &[String], log_path: &Path) -> Result<u32> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let stdout = File::create(log_path)
        .with_context(|| format!("failed to create {}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("failed to duplicate {}", log_path.display()))?;
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))?;
    Ok(child.id())
}

fn spawn_quick_tunnel(program: &Path, port: u16, log_path: &Path) -> Result<(u32, String)> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let stdout = File::create(log_path)
        .with_context(|| format!("failed to create {}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("failed to duplicate {}", log_path.display()))?;
    let target = format!("http://{DEFAULT_LOCAL_HOST}:{port}");
    let mut child = Command::new(program)
        .args(["tunnel", "--url", target.as_str(), "--no-autoupdate"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))?;

    let deadline = Instant::now() + QUICK_TUNNEL_TIMEOUT;
    loop {
        if let Ok(log) = fs::read_to_string(log_path) {
            if let Some(url) = extract_quick_tunnel_url(&log) {
                return Ok((child.id(), url));
            }
        }

        if let Some(status) = child.try_wait().context("failed to check cloudflared")? {
            if let Ok(log) = fs::read_to_string(log_path) {
                if let Some(url) = extract_quick_tunnel_url(&log) {
                    return Ok((child.id(), url));
                }
            }
            bail!(
                "cloudflared exited before assigning a Quick Tunnel URL ({}); see {}",
                status,
                log_path.display()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "cloudflared did not assign a *.trycloudflare.com URL within {} seconds; see {}",
                QUICK_TUNNEL_TIMEOUT.as_secs(),
                log_path.display()
            );
        }
        thread::sleep(QUICK_TUNNEL_POLL_INTERVAL);
    }
}

fn cloudflared_log_path(port: u16, kind: &str) -> PathBuf {
    env::temp_dir().join(format!("rhm-node-cloudflared-{kind}-{port}.log"))
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn path_for_yaml(path: &Path) -> String {
    path_string(path).replace('\\', "/")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;

    fn options(mode: ExposureMode, hostname: Option<&str>) -> SetupOptions {
        let mut options = SetupOptions::new(mode, DEFAULT_LOCAL_HOST, 8096);
        options.hostname = hostname.map(str::to_string);
        options
    }

    #[test]
    fn tailscale_dns_name_is_read_from_self_and_trailing_dot_is_removed() {
        let parsed = parse_tailscale_dns_name(
            r#"{
                "BackendState": "Running",
                "Self": { "DNSName": "workstation.tailnet.ts.net." }
            }"#,
        )
        .unwrap();
        assert_eq!(parsed, "workstation.tailnet.ts.net");
    }

    #[test]
    fn tailscale_dns_name_accepts_legacy_lowercase_shape() {
        let parsed =
            parse_tailscale_dns_name(r#"{"self":{"DNSName":"legacy.tailnet.ts.net."}}"#).unwrap();
        assert_eq!(parsed, "legacy.tailnet.ts.net");
        assert!(parse_tailscale_dns_name(r#"{"BackendState":"Running"}"#).is_err());
    }

    #[test]
    fn tailscale_dry_run_returns_the_exact_funnel_command_and_clients() {
        let result = setup_tailscale_funnel(
            &options(ExposureMode::TailscaleFunnel, Some("node.tailnet.ts.net")),
            true,
        )
        .unwrap();

        assert!(result.dry_run);
        assert!(!result.executed);
        assert_eq!(
            result.commands,
            vec!["tailscale funnel --bg http://127.0.0.1:8096".to_string()]
        );
        assert_eq!(result.endpoint_url, "https://node.tailnet.ts.net/mcp");
        assert_eq!(
            result.client_configs["claude"]["mcpServers"][MCP_SERVER_KEY]["url"],
            "https://node.tailnet.ts.net/mcp"
        );
        assert_eq!(
            result.client_configs["gemini"]["mcpServers"][MCP_SERVER_KEY]["httpUrl"],
            "https://node.tailnet.ts.net/mcp"
        );
        assert_eq!(
            result.client_configs["chatgpt"]["mcpServers"][MCP_SERVER_KEY]["url"],
            "https://node.tailnet.ts.net/mcp"
        );
        assert!(result.config_yml.is_none());
    }

    #[test]
    fn hostname_normalization_accepts_urls_and_rejects_paths() {
        assert_eq!(
            normalize_hostname("https://node.tailnet.ts.net./").unwrap(),
            "node.tailnet.ts.net"
        );
        assert_eq!(
            normalize_hostname("mcp.example.com").unwrap(),
            "mcp.example.com"
        );
        assert!(normalize_hostname("https://mcp.example.com/a/path").is_err());
        assert!(normalize_hostname("").is_err());
    }

    #[test]
    fn hostname_normalization_rejects_non_dns_characters() {
        for invalid in [
            "mcp.example.com\"",
            "mcp.example.com'",
            "mcp.example.com[",
            "mcp.example.com]",
            "mcp example.com",
            "mcp.example.com\nnext",
            "mcp.example.com\t",
            "mcp.example.com\0",
            " mcp.example.com",
            "mcp.example.com ",
            "mcp.example.com/evil",
            "[::1]",
        ] {
            assert!(
                normalize_hostname(invalid).is_err(),
                "accepted invalid hostname {invalid:?}"
            );
        }
    }

    #[test]
    fn cloudflare_quick_tunnel_uses_the_exact_no_autoupdate_command() {
        let result =
            setup_cloudflare_no_auth(&options(ExposureMode::CloudflareNoAuth, None), true).unwrap();

        assert!(!result.executed);
        assert_eq!(
            result.commands,
            vec!["cloudflared tunnel --url http://127.0.0.1:8096 --no-autoupdate".to_string()]
        );
        assert_eq!(
            result.launch_command,
            "rhm-node --host 127.0.0.1 --port 8096 --no-auth"
        );
        assert_eq!(result.endpoint_url, QUICK_TUNNEL_PLACEHOLDER);
        assert!(result.config_yml.is_none());
        assert!(result.config_path.is_none());
    }

    #[test]
    fn cloudflare_named_tunnel_config_is_no_auth_and_maps_ingress() {
        let result = setup_cloudflare_no_auth(
            &options(ExposureMode::CloudflareNoAuth, Some("mcp.example.com")),
            true,
        )
        .unwrap();

        let config = result.config_yml.as_deref().unwrap();
        assert!(config.contains("ingress:\n  - hostname: mcp.example.com\n"));
        assert!(config.contains("    service: http://127.0.0.1:8096\n"));
        assert!(config.contains("  - service: http_status:404\n"));
        assert!(!config.lines().any(|line| {
            let line = line.trim_start().to_ascii_lowercase();
            line.starts_with("access") || line.starts_with("oauth")
        }));
        assert_eq!(result.endpoint_url, "https://mcp.example.com/mcp");
        assert_eq!(
            result.launch_command,
            "rhm-node --host 127.0.0.1 --port 8096 --no-auth"
        );
        assert!(result.commands[0].ends_with("run rhm-node-8096"));
        assert_eq!(
            Path::new(result.config_path.as_deref().unwrap())
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some("config.yml")
        );
        assert!(!result.executed);
    }

    #[test]
    fn yaml_quoting_escapes_windows_paths_and_special_characters() {
        assert_eq!(
            yaml_quote("C:\\Users\\me\\creds.json"),
            "\"C:\\\\Users\\\\me\\\\creds.json\""
        );
        assert_eq!(yaml_quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(yaml_quote("line1\nline2"), "\"line1\\nline2\"");
        assert_eq!(yaml_quote("tab\there"), "\"tab\\there\"");
    }

    #[test]
    fn named_tunnel_config_quotes_the_credentials_file() {
        let rendered = render_named_tunnel_config(
            "rhm-node-8096",
            "C:\\Users\\me\\creds file.json",
            "mcp.example.com",
            8096,
        );
        assert!(rendered.contains("credentials-file: \"C:\\\\Users\\\\me\\\\creds file.json\"\n"));
        assert!(rendered.contains("ingress:\n"));
    }

    #[test]
    fn token_is_never_put_in_the_no_auth_client_config() {
        let mut options = options(ExposureMode::CloudflareNoAuth, None);
        options.token = Some("super-secret".to_string());
        let result = setup_cloudflare_no_auth(&options, true).unwrap();
        let rendered = result.client_configs.to_string();
        assert!(!rendered.contains("super-secret"));
        assert!(!rendered.to_ascii_lowercase().contains("authorization"));
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains("token is ignored")));
    }

    #[test]
    fn quick_tunnel_url_is_extracted_from_cloudflared_noise() {
        let output = "\u{1b}[36mINF\u{1b}[0m |  https://calm-river-1234.trycloudflare.com  |\n\
                      INF | (the tunnel is live)";
        assert_eq!(
            extract_quick_tunnel_url(output).as_deref(),
            Some("https://calm-river-1234.trycloudflare.com")
        );
        assert!(extract_quick_tunnel_url("https://example.com").is_none());
    }

    #[test]
    fn quick_tunnel_url_requires_a_real_subdomain() {
        assert!(extract_quick_tunnel_url("https://trycloudflare.com").is_none());
        assert!(extract_quick_tunnel_url("https://trycloudflare.com/mcp").is_none());
        assert!(extract_quick_tunnel_url("https://.trycloudflare.com").is_none());
        assert_eq!(
            extract_quick_tunnel_url("https://calm-river-1234.trycloudflare.com").as_deref(),
            Some("https://calm-river-1234.trycloudflare.com")
        );
    }

    #[test]
    fn semver_comparison_handles_release_prerelease_and_build_metadata() {
        assert_eq!(compare_versions("v0.7.5", "0.7.6"), Some(Ordering::Less));
        assert!(is_newer_version("0.7.6", "0.7.5"));
        assert!(!is_newer_version("v0.7.6", "0.7.6+build.9"));
        assert_eq!(
            compare_versions("0.8.0-rc.2", "0.8.0-rc.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("0.8.0", "0.8.0-rc.10"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_versions("1.2.3+one", "1.2.3+two"),
            Some(Ordering::Equal)
        );
        assert!(parse_version("not-a-version").is_none());
    }

    #[test]
    fn sha256sums_parser_accepts_gnu_formats_and_ignores_junk() {
        let first = "a".repeat(64);
        let second = "b".repeat(64);
        let contents = format!(
            "\u{feff}# generated file\r\n\
             {first}  rhm-node-windows.exe\r\n\
             {second} *rhm-node-linux\r\n\
             not-a-digest  ignored.bin\r\n\
             {first}  file with spaces.tar.gz\r\n"
        );

        let parsed = parse_sha256sums(&contents);
        assert_eq!(
            parsed.get("rhm-node-windows.exe").map(String::as_str),
            Some(first.as_str())
        );
        assert_eq!(
            parsed.get("rhm-node-linux").map(String::as_str),
            Some(second.as_str())
        );
        assert_eq!(
            parsed.get("file with spaces.tar.gz").map(String::as_str),
            Some(first.as_str())
        );
        assert!(!parsed.contains_key("ignored.bin"));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn release_summary_is_compact_and_uses_semver() {
        let payload = json!({
            "tag_name": "v0.7.6",
            "name": "v0.7.6",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/LevRa7/remote-harness-mcp-rs/releases/tag/v0.7.6",
            "body": "a long changelog that must not leak into the compact summary",
            "assets": [{ "name": "rhm-node.exe" }]
        });

        let payload_json = payload.to_string();
        let summary = check_release_summary("0.7.5", &payload_json).unwrap();
        assert!(summary.update_available);
        assert_eq!(summary.current_version, "0.7.5");
        assert_eq!(summary.latest, "0.7.6");
        assert_eq!(summary.release.tag, "v0.7.6");
        assert_eq!(summary.release.version, "0.7.6");

        let compact = serde_json::to_value(&summary).unwrap();
        assert_eq!(
            compact,
            json!({
                "current_version": "0.7.5",
                "latest": "0.7.6",
                "update_available": true,
                "release": {
                    "tag": "v0.7.6",
                    "version": "0.7.6",
                    "html_url": "https://github.com/LevRa7/remote-harness-mcp-rs/releases/tag/v0.7.6"
                }
            })
        );

        let up_to_date = check_release_summary("v0.7.6", &payload_json).unwrap();
        assert!(!up_to_date.update_available);
        assert_eq!(up_to_date.current_version, "0.7.6");
        assert_eq!(up_to_date.latest, "0.7.6");
    }

    #[test]
    fn release_array_prefers_stable_and_skips_drafts() {
        let payload = json!([
            {
                "tag_name": "v0.8.0-rc.1",
                "draft": false,
                "prerelease": true,
                "html_url": "https://example.invalid/rc"
            },
            {
                "tag_name": "v0.8.0",
                "draft": true,
                "html_url": "https://example.invalid/draft"
            },
            {
                "tag_name": "v0.7.6",
                "draft": false,
                "prerelease": false,
                "html_url": "https://example.invalid/stable"
            }
        ]);

        let summary = check_release_summary("0.7.5", &payload.to_string()).unwrap();
        assert_eq!(summary.latest, "0.7.6");
        assert_eq!(summary.release.tag, "v0.7.6");
        assert_eq!(summary.release.html_url, "https://example.invalid/stable");
        assert!(summary.update_available);
    }

    #[test]
    fn named_tunnel_credentials_are_resolved_by_uuid_not_tunnel_name() {
        let home = std::env::temp_dir().join(format!(
            "rhm-setup-creds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();

        let tunnel_name = "rhm-node-8096";
        let tunnel_id = "6ff42ae2-765d-4adf-8112-31c55c1551ef";
        let uuid_file = home.join(format!("{tunnel_id}.json"));

        // A decoy named after the tunnel (the old wrong assumption) with
        // different credentials must never be selected.
        fs::write(
            home.join(format!("{tunnel_name}.json")),
            r#"{"TunnelID":"00000000-0000-0000-0000-000000000000","TunnelName":"someone-else"}"#,
        )
        .unwrap();
        fs::write(
            &uuid_file,
            format!(r#"{{"TunnelID":"{tunnel_id}","TunnelName":"{tunnel_name}"}}"#),
        )
        .unwrap();

        assert_eq!(
            find_named_tunnel_credentials(&home, tunnel_name, None),
            Some(uuid_file.clone())
        );
        assert_eq!(
            find_named_tunnel_credentials(&home, tunnel_name, Some(tunnel_id)),
            Some(uuid_file)
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn tunnel_list_parser_matches_names_and_rejects_unsafe_ids() {
        let output = r#"[
            {"id": "11111111-1111-1111-1111-111111111111", "name": "other"},
            {"id": "6ff42ae2-765d-4adf-8112-31c55c1551ef", "name": "rhm-node-8096"}
        ]"#;
        assert_eq!(
            parse_tunnel_id_from_list(output, "rhm-node-8096").as_deref(),
            Some("6ff42ae2-765d-4adf-8112-31c55c1551ef")
        );
        assert_eq!(parse_tunnel_id_from_list(output, "missing"), None);

        let wrapped =
            r#"{"tunnels":[{"uuid":"abcdef01-2345-6789-abcd-ef0123456789","name":"wrapped"}]}"#;
        assert_eq!(
            parse_tunnel_id_from_list(wrapped, "wrapped").as_deref(),
            Some("abcdef01-2345-6789-abcd-ef0123456789")
        );

        // A hostile cloudflared output must not be able to escape the
        // credentials directory through the tunnel id.
        for unsafe_id in [
            "../../outside",
            r"..\\outside",
            "subdir/id",
            r"C:\Windows\evil",
            "",
            "not-a-uuid!",
        ] {
            let output = serde_json::json!([
                {"id": unsafe_id, "name": "rhm-node-8096"}
            ])
            .to_string();
            assert_eq!(
                parse_tunnel_id_from_list(&output, "rhm-node-8096"),
                None,
                "accepted unsafe tunnel id {unsafe_id:?}"
            );
        }
        assert_eq!(parse_tunnel_id_from_list("not json", "rhm-node-8096"), None);
    }

    #[test]
    fn setup_dispatch_rejects_a_mode_mismatch() {
        let error = setup_cloudflare_no_auth(&options(ExposureMode::TailscaleFunnel, None), true)
            .unwrap_err();
        assert!(error.to_string().contains("mode mismatch"));
    }
}
