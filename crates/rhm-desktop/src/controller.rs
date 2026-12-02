//! Cross-platform node lifecycle controller shared by the Windows GUI/tray shell
//! and unit tests.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rhm_node::server::{EventCallback, NodeConfig, NodeEvent, NodeHandle};
use tokio::runtime::Runtime;

use crate::config::{normalize_language, DesktopConfig, IsolationMode, TunnelMode};
use crate::ipc::UiCommand;
use crate::qr::{build_client_config_json, build_mcp_endpoint_url, render_qr_svg};
use crate::state::{DesktopStateSnapshot, LogEntry, NodeStatus};

const MAX_LOGS: usize = 400;

/// Callback fired whenever state changes so the UI & tray can re-render.
pub type StateChangedCallback = Arc<dyn Fn() + Send + Sync>;

/// Outcome returned by [`NodeController::handle_command`] for platform-specific
/// side effects (clipboard, folder picker, browser launch, app exit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    Handled,
    PickWorkspace,
    CopyText { label: String, text: String },
    OpenUrl { url: String },
    QuitApp,
}

#[derive(Debug, Default)]
struct RuntimeView {
    status: NodeStatus,
    bound_port: Option<u16>,
    usage_today: u64,
    public_url: Option<String>,
    tunnel_verified: bool,
    tailscale_state: Option<String>,
    tailscale_auth_url: Option<String>,
    cloudflare_edge: Option<String>,
    last_error: Option<String>,
    paused: bool,
    auth_mode: String,
    active_token: Option<String>,
}

/// Owns the embedded Tokio runtime, `NodeHandle`, persisted config, and logs.
pub struct NodeController {
    rt: Runtime,
    config: Mutex<DesktopConfig>,
    config_path: PathBuf,
    runtime: Mutex<RuntimeView>,
    handle: Mutex<Option<NodeHandle>>,
    logs: Mutex<VecDeque<LogEntry>>,
    on_change: Mutex<Option<StateChangedCallback>>,
}

impl NodeController {
    pub fn new(mut config: DesktopConfig, config_path: PathBuf) -> anyhow::Result<Arc<Self>> {
        config.language = normalize_language(&config.language);
        if !config.no_auth {
            let _ = config.ensure_token();
        }
        let rt = Runtime::new()?;
        let initial_token = if config.no_auth {
            None
        } else {
            config.token.clone()
        };
        let auth_mode = if config.no_auth {
            "no-auth".to_string()
        } else {
            "bearer".to_string()
        };

        let controller = Arc::new(Self {
            rt,
            config: Mutex::new(config),
            config_path,
            runtime: Mutex::new(RuntimeView {
                status: NodeStatus::Stopped,
                auth_mode,
                active_token: initial_token,
                ..RuntimeView::default()
            }),
            handle: Mutex::new(None),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOGS)),
            on_change: Mutex::new(None),
        });
        controller.push_log("INFO", "Remote Harness MCP desktop initialized");
        Ok(controller)
    }

    pub fn set_on_change(&self, cb: StateChangedCallback) {
        *lock(&self.on_change) = Some(cb);
    }

    fn notify_changed(&self) {
        let cb = lock(&self.on_change).clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    pub fn push_log(&self, level: &str, message: impl Into<String>) {
        let msg = message.into();
        let entry = LogEntry {
            timestamp: format_wall_clock(),
            level: level.to_string(),
            message: msg,
        };
        let mut logs = lock(&self.logs);
        if logs.len() >= MAX_LOGS {
            logs.pop_front();
        }
        logs.push_back(entry);
    }

    pub fn clear_logs(&self) {
        lock(&self.logs).clear();
        self.notify_changed();
    }

    fn persist_config(&self, cfg: &DesktopConfig) {
        if let Err(err) = cfg.save_to(&self.config_path) {
            self.push_log("WARN", format!("Failed to save config: {err}"));
        }
    }

    /// Start the embedded `rhm-node` server asynchronously.
    pub fn start_node(self: &Arc<Self>) {
        if lock(&self.handle).is_some() {
            return;
        }
        let cfg = {
            let mut cfg = lock(&self.config);
            if !cfg.no_auth {
                let _ = cfg.ensure_token();
            }
            self.persist_config(&cfg);
            cfg.clone()
        };

        {
            let mut rt_view = lock(&self.runtime);
            rt_view.status = NodeStatus::Starting;
            rt_view.last_error = None;
            rt_view.public_url = None;
            rt_view.tunnel_verified = false;
            rt_view.tailscale_auth_url = None;
            rt_view.tailscale_state = None;
            rt_view.cloudflare_edge = None;
            rt_view.paused = false;
        }
        self.push_log(
            "INFO",
            format!(
                "Starting node '{}' on port {} ({})",
                cfg.server_name,
                cfg.port,
                cfg.tunnel_mode.label()
            ),
        );
        self.notify_changed();

        let data_dir = DesktopConfig::app_data_dir();
        let token_file = data_dir.join(".mcp_token");
        let state_dir = data_dir.join(".tsnet-state");

        let effective_no_auth = cfg.no_auth && cfg.tunnel_mode == TunnelMode::Cloudflare;
        let node_cfg = NodeConfig {
            host: "127.0.0.1".to_string(),
            port: cfg.port,
            workspace: Some(PathBuf::from(&cfg.workspace)),
            read_only: cfg.read_only,
            write_roots: Vec::new(),
            no_shell: false,
            token: if effective_no_auth {
                None
            } else {
                cfg.token.clone()
            },
            no_auth: effective_no_auth,
            server_name: Some(cfg.server_name.clone()),
            funnel: cfg.tunnel_mode == TunnelMode::TailscaleFunnel,
            cloudflare: cfg.tunnel_mode == TunnelMode::Cloudflare,
            token_file,
            state_dir: Some(state_dir),
        };

        let weak = Arc::downgrade(self);
        let on_event: EventCallback = Arc::new(move |event: NodeEvent| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.on_node_event(event);
            }
        });

        let ctrl = Arc::clone(self);
        self.rt.spawn(async move {
            match rhm_node::server::start_node(node_cfg, Some(on_event)).await {
                Ok(handle) => {
                    handle.set_language(&cfg.language);
                    handle.set_remote_control(cfg.remote_control);
                    handle.set_sandbox(cfg.isolation.is_enabled(), cfg.isolation.has_network());
                    let bound_port = handle.local_addr().port();
                    let auth_mode = handle.auth_mode().to_string();
                    let bearer = handle.bearer_token().map(str::to_string);
                    let cf_url = handle.cloudflare_url().map(str::to_string);

                    *lock(&ctrl.handle) = Some(handle);
                    {
                        let mut view = lock(&ctrl.runtime);
                        view.bound_port = Some(bound_port);
                        view.auth_mode = auth_mode;
                        view.active_token = bearer;
                        if let Some(url) = cf_url.as_ref() {
                            view.public_url = Some(url.clone());
                        }
                        match cfg.tunnel_mode {
                            TunnelMode::Localhost => {
                                view.tunnel_verified = true;
                                view.status = if view.paused {
                                    NodeStatus::Paused
                                } else {
                                    NodeStatus::Online
                                };
                            }
                            TunnelMode::Cloudflare => {
                                if cf_url.is_some() || view.public_url.is_some() {
                                    view.tunnel_verified = true;
                                    view.status = if view.paused {
                                        NodeStatus::Paused
                                    } else {
                                        NodeStatus::Online
                                    };
                                } else if !matches!(view.status, NodeStatus::Paused) {
                                    view.status = NodeStatus::Starting;
                                }
                            }
                            TunnelMode::TailscaleFunnel => {
                                if view.tunnel_verified {
                                    view.status = if view.paused {
                                        NodeStatus::Paused
                                    } else {
                                        NodeStatus::Online
                                    };
                                } else if !matches!(view.status, NodeStatus::Paused) {
                                    view.status = NodeStatus::Starting;
                                }
                            }
                        }
                    }
                    ctrl.notify_changed();
                }
                Err(err) => {
                    {
                        let mut view = lock(&ctrl.runtime);
                        view.status = NodeStatus::Error;
                        view.last_error = Some(err.to_string());
                    }
                    ctrl.push_log("ERROR", format!("Failed to start node: {err}"));
                    ctrl.notify_changed();
                }
            }
        });
    }

    /// Gracefully stop the embedded `rhm-node` server asynchronously.
    pub fn stop_node(self: &Arc<Self>) {
        let handle = lock(&self.handle).take();
        if let Some(handle) = handle {
            self.push_log("INFO", "Stopping node...");
            let ctrl = Arc::clone(self);
            self.rt.spawn(async move {
                if let Err(err) = handle.shutdown().await {
                    ctrl.push_log("WARN", format!("Node shutdown warning: {err}"));
                }
                {
                    let mut view = lock(&ctrl.runtime);
                    view.status = NodeStatus::Stopped;
                    view.public_url = None;
                    view.tunnel_verified = false;
                    view.tailscale_auth_url = None;
                    view.tailscale_state = None;
                    view.cloudflare_edge = None;
                    view.paused = false;
                }
                ctrl.notify_changed();
            });
        } else {
            let mut view = lock(&self.runtime);
            view.status = NodeStatus::Stopped;
            view.tunnel_verified = false;
            drop(view);
            self.notify_changed();
        }
    }

    /// Stop the running node (if any) and start a fresh instance.
    pub fn restart_node(self: &Arc<Self>) {
        let handle = lock(&self.handle).take();
        let ctrl = Arc::clone(self);
        self.push_log("INFO", "Restarting node...");
        self.rt.spawn(async move {
            if let Some(handle) = handle {
                let _ = handle.shutdown().await;
            }
            ctrl.start_node();
        });
    }

    /// Synchronous shutdown used when the desktop application exits.
    pub fn shutdown_blocking(&self) {
        if let Some(handle) = lock(&self.handle).take() {
            let _ = self.rt.block_on(handle.shutdown());
        }
    }

    fn on_node_event(&self, event: NodeEvent) {
        match event {
            NodeEvent::Listening {
                addr,
                server_name,
                auth_mode,
                bearer_token,
            } => {
                let tunnel_mode = lock(&self.config).tunnel_mode;
                {
                    let mut view = lock(&self.runtime);
                    view.bound_port = Some(addr.port());
                    view.auth_mode = auth_mode.clone();
                    view.active_token = bearer_token;
                    match tunnel_mode {
                        TunnelMode::Localhost => {
                            view.tunnel_verified = true;
                            if !matches!(view.status, NodeStatus::Paused) {
                                view.status = NodeStatus::Online;
                            }
                        }
                        TunnelMode::Cloudflare => {
                            if view.tunnel_verified || view.public_url.is_some() {
                                view.tunnel_verified = true;
                                if !matches!(view.status, NodeStatus::Paused) {
                                    view.status = NodeStatus::Online;
                                }
                            } else if !matches!(view.status, NodeStatus::Paused) {
                                view.status = NodeStatus::Starting;
                            }
                        }
                        TunnelMode::TailscaleFunnel => {
                            if view.tunnel_verified {
                                if !matches!(view.status, NodeStatus::Paused) {
                                    view.status = NodeStatus::Online;
                                }
                            } else if !matches!(view.status, NodeStatus::Paused) {
                                view.status = NodeStatus::Starting;
                            }
                        }
                    }
                }
                self.push_log(
                    "INFO",
                    format!("Listening on http://{addr} (node={server_name}, auth={auth_mode})"),
                );
            }
            NodeEvent::CloudflareReady { url, edge, .. } => {
                {
                    let mut view = lock(&self.runtime);
                    view.public_url = Some(url.clone());
                    view.cloudflare_edge = Some(edge.clone());
                    view.tunnel_verified = true;
                    if !matches!(
                        view.status,
                        NodeStatus::Paused | NodeStatus::Stopped | NodeStatus::Error
                    ) {
                        view.status = NodeStatus::Online;
                    }
                }
                self.push_log(
                    "INFO",
                    format!("Cloudflare Tunnel ready: {url} (edge {edge})"),
                );
            }
            NodeEvent::TailscaleStarting { hostname, port } => {
                {
                    let mut view = lock(&self.runtime);
                    view.tailscale_state = Some("Starting".to_string());
                }
                self.push_log(
                    "INFO",
                    format!("Starting Tailscale Funnel for {hostname} (:{port})"),
                );
            }
            NodeEvent::TailscaleState { state } => {
                {
                    let mut view = lock(&self.runtime);
                    view.tailscale_state = Some(state.clone());
                    if state == "Verified" {
                        view.tunnel_verified = true;
                        view.tailscale_auth_url = None;
                        if !matches!(
                            view.status,
                            NodeStatus::Paused | NodeStatus::Stopped | NodeStatus::Error
                        ) {
                            view.status = NodeStatus::Online;
                        }
                    }
                }
                self.push_log("DEBUG", format!("Tailscale state: {state}"));
            }
            NodeEvent::TailscaleAuthUrl { url } => {
                {
                    let mut view = lock(&self.runtime);
                    view.tailscale_auth_url = Some(url.clone());
                }
                self.push_log("WARN", format!("Tailscale login required: {url}"));
            }
            NodeEvent::TailscaleReady { url, .. } => {
                {
                    let mut view = lock(&self.runtime);
                    view.public_url = Some(url.clone());
                    view.tailscale_auth_url = None;
                    if !view.tunnel_verified {
                        view.tailscale_state = Some("Verifying".to_string());
                        if !matches!(
                            view.status,
                            NodeStatus::Paused | NodeStatus::Stopped | NodeStatus::Error
                        ) {
                            view.status = NodeStatus::Starting;
                        }
                    }
                }
                self.push_log("INFO", format!("Tailscale Funnel ready: {url}"));
            }
            NodeEvent::TailscaleError { message } => {
                {
                    let mut view = lock(&self.runtime);
                    view.last_error = Some(message.clone());
                    view.tailscale_state = Some("Error".to_string());
                }
                self.push_log("ERROR", format!("Tailscale Funnel error: {message}"));
            }
            NodeEvent::ToolCall {
                tool,
                args_summary,
                result_summary,
                ok,
                elapsed_ms,
            } => {
                let level = if ok { "MCP" } else { "ERROR" };
                self.push_log(
                    level,
                    format!("{tool}({args_summary}) [{elapsed_ms}ms] -> {result_summary}"),
                );
            }
            NodeEvent::Stopped => {
                {
                    let mut view = lock(&self.runtime);
                    view.status = NodeStatus::Stopped;
                    view.public_url = None;
                    view.tunnel_verified = false;
                    view.tailscale_auth_url = None;
                    view.tailscale_state = None;
                }
                self.push_log("INFO", "Node stopped");
            }
        }
        self.notify_changed();
    }

    /// Poll live counters and remote `node_control` changes from `NodeHandle`.
    /// Returns `true` when any visible field changed.
    pub fn sync_from_node(&self) -> bool {
        let (calls, snap) = {
            let guard = lock(&self.handle);
            let Some(handle) = guard.as_ref() else {
                return false;
            };
            (handle.tool_calls_count(), handle.runtime_snapshot())
        };
        let (read_only, workspace, paused, remote_control, sb_enabled, sb_network) = snap;
        let workspace_str = workspace.to_string_lossy().into_owned();
        let isolation = IsolationMode::from_flags(sb_enabled, sb_network);

        let mut changed = false;
        let tunnel_mode = {
            let mut cfg = lock(&self.config);
            if cfg.read_only != read_only {
                cfg.read_only = read_only;
                changed = true;
            }
            if cfg.workspace != workspace_str {
                cfg.workspace = workspace_str;
                changed = true;
            }
            if cfg.remote_control != remote_control {
                cfg.remote_control = remote_control;
                changed = true;
            }
            if cfg.isolation != isolation {
                cfg.isolation = isolation;
                changed = true;
            }
            if changed {
                self.persist_config(&cfg);
            }
            cfg.tunnel_mode
        };
        {
            let mut view = lock(&self.runtime);
            if view.usage_today != calls {
                view.usage_today = calls;
                changed = true;
            }
            if view.paused != paused {
                view.paused = paused;
                if paused {
                    view.status = NodeStatus::Paused;
                } else if view.tunnel_verified || tunnel_mode == TunnelMode::Localhost {
                    view.status = NodeStatus::Online;
                } else {
                    view.status = NodeStatus::Starting;
                }
                changed = true;
            }
        }
        changed
    }

    /// Handle a command coming from the WebView UI or System Tray menu.
    pub fn handle_command(self: &Arc<Self>, cmd: UiCommand) -> CommandOutcome {
        match cmd {
            UiCommand::GetState => {
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::StartNode => {
                self.start_node();
                CommandOutcome::Handled
            }
            UiCommand::StopNode => {
                self.stop_node();
                CommandOutcome::Handled
            }
            UiCommand::RestartNode => {
                self.restart_node();
                CommandOutcome::Handled
            }
            UiCommand::SetPaused { paused } => {
                if let Some(handle) = lock(&self.handle).as_ref() {
                    handle.set_paused(paused);
                }
                {
                    let mut view = lock(&self.runtime);
                    view.paused = paused;
                    if matches!(view.status, NodeStatus::Online | NodeStatus::Paused) {
                        view.status = if paused {
                            NodeStatus::Paused
                        } else {
                            NodeStatus::Online
                        };
                    }
                }
                self.push_log(
                    "INFO",
                    if paused {
                        "Node paused"
                    } else {
                        "Node resumed"
                    },
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetReadOnly { read_only } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.read_only = read_only;
                    self.persist_config(&cfg);
                }
                if let Some(handle) = lock(&self.handle).as_ref() {
                    handle.set_read_only(read_only);
                }
                self.push_log(
                    "INFO",
                    if read_only {
                        "Access mode switched to Read-only (live)"
                    } else {
                        "Access mode switched to Full access (live)"
                    },
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetWorkspace { path } => {
                let trimmed = path.trim().to_string();
                if !trimmed.is_empty() {
                    {
                        let mut cfg = lock(&self.config);
                        cfg.workspace = trimmed.clone();
                        self.persist_config(&cfg);
                    }
                    if let Some(handle) = lock(&self.handle).as_ref() {
                        handle.set_workspace(PathBuf::from(&trimmed));
                    }
                    self.push_log("INFO", format!("Workspace updated to {trimmed}"));
                    self.notify_changed();
                }
                CommandOutcome::Handled
            }
            UiCommand::PickWorkspace => CommandOutcome::PickWorkspace,
            UiCommand::SetIsolation { mode } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.isolation = mode;
                    self.persist_config(&cfg);
                }
                if let Some(handle) = lock(&self.handle).as_ref() {
                    handle.set_sandbox(mode.is_enabled(), mode.has_network());
                }
                self.push_log("INFO", format!("Isolation mode set to {mode:?}"));
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetRemoteControl { enabled } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.remote_control = enabled;
                    self.persist_config(&cfg);
                }
                if let Some(handle) = lock(&self.handle).as_ref() {
                    handle.set_remote_control(enabled);
                }
                self.push_log(
                    "INFO",
                    if enabled {
                        "Remote control enabled"
                    } else {
                        "Remote control disabled"
                    },
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetTunnelMode { mode } => {
                let is_running = lock(&self.handle).is_some();
                {
                    let mut cfg = lock(&self.config);
                    cfg.tunnel_mode = mode;
                    if mode != TunnelMode::Cloudflare {
                        cfg.no_auth = false;
                    }
                    self.persist_config(&cfg);
                }
                self.push_log("INFO", format!("Tunnel mode set to {}", mode.label()));
                self.notify_changed();
                if is_running {
                    self.restart_node();
                }
                CommandOutcome::Handled
            }
            UiCommand::SetNoAuth { no_auth } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.no_auth = no_auth;
                    if !no_auth {
                        let _ = cfg.ensure_token();
                    }
                    self.persist_config(&cfg);
                }
                self.push_log(
                    "INFO",
                    if no_auth {
                        "Cloudflare no-auth enabled"
                    } else {
                        "Bearer token auth enabled"
                    },
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetServerName { name } => {
                let trimmed = name.trim().to_string();
                if !trimmed.is_empty() {
                    let mut cfg = lock(&self.config);
                    cfg.server_name = trimmed;
                    self.persist_config(&cfg);
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetPort { port } => {
                if port > 0 {
                    let mut cfg = lock(&self.config);
                    cfg.port = port;
                    self.persist_config(&cfg);
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetLanguage { language } => {
                let norm = normalize_language(&language);
                {
                    let mut cfg = lock(&self.config);
                    cfg.language = norm.clone();
                    self.persist_config(&cfg);
                }
                if let Some(handle) = lock(&self.handle).as_ref() {
                    handle.set_language(&norm);
                }
                self.push_log("INFO", format!("Language switched to {norm}"));
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::RegenerateToken => {
                let fresh = {
                    let mut cfg = lock(&self.config);
                    let t = cfg.regenerate_token();
                    self.persist_config(&cfg);
                    t
                };
                {
                    let mut view = lock(&self.runtime);
                    view.active_token = Some(fresh);
                }
                self.push_log("INFO", "Generated new bearer token");
                self.notify_changed();
                if lock(&self.handle).is_some() {
                    self.restart_node();
                }
                CommandOutcome::Handled
            }
            UiCommand::CopyText { label, text } => CommandOutcome::CopyText { label, text },
            UiCommand::OpenUrl { url } => CommandOutcome::OpenUrl { url },
            UiCommand::ClearLogs => {
                self.clear_logs();
                CommandOutcome::Handled
            }
            UiCommand::QuitApp => CommandOutcome::QuitApp,
        }
    }

    /// Build a complete serializable UI state snapshot.
    pub fn snapshot(&self) -> DesktopStateSnapshot {
        let cfg = lock(&self.config).clone();
        let view = lock(&self.runtime);
        let logs: Vec<LogEntry> = lock(&self.logs).iter().cloned().collect();

        let effective_port = view.bound_port.unwrap_or(cfg.port);
        let local_url = format!("http://127.0.0.1:{effective_port}");
        let base_origin = view.public_url.as_deref().unwrap_or(&local_url);
        let effective_no_auth = cfg.no_auth && cfg.tunnel_mode == TunnelMode::Cloudflare;
        let token = if effective_no_auth {
            None
        } else {
            view.active_token.clone().or_else(|| cfg.token.clone())
        };

        let mcp_base_url = format!("{}/mcp", base_origin.trim_end_matches('/'));
        let mcp_endpoint = build_mcp_endpoint_url(base_origin, token.as_deref());
        let client_config_json =
            build_client_config_json(&cfg.server_name, &mcp_base_url, token.as_deref());
        let qr_url_svg = render_qr_svg(&mcp_endpoint).unwrap_or_default();
        let qr_json_svg = render_qr_svg(&client_config_json).unwrap_or_default();

        DesktopStateSnapshot {
            status: view.status,
            status_label: view.status.label().to_string(),
            node_name: cfg.server_name,
            port: effective_port,
            usage_today: view.usage_today,
            tunnel_mode: cfg.tunnel_mode,
            tunnel_verified: view.tunnel_verified,
            public_url: view.public_url.clone(),
            local_url,
            mcp_base_url,
            mcp_endpoint,
            tailscale_state: view.tailscale_state.clone(),
            tailscale_auth_url: view.tailscale_auth_url.clone(),
            cloudflare_edge: view.cloudflare_edge.clone(),
            last_error: view.last_error.clone(),
            read_only: cfg.read_only,
            paused: view.paused,
            workspace: cfg.workspace,
            isolation: cfg.isolation,
            remote_control: cfg.remote_control,
            no_auth: effective_no_auth,
            token,
            auth_mode: view.auth_mode.clone(),
            qr_url_svg,
            qr_json_svg,
            client_config_json,
            language: normalize_language(&cfg.language),
            logs,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn format_wall_clock() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_language_normalizes_and_persists() {
        let (ctrl, dir) = test_controller("lang");

        assert_eq!(
            ctrl.handle_command(UiCommand::SetLanguage {
                language: "ru-RU".to_string()
            }),
            CommandOutcome::Handled
        );
        assert_eq!(ctrl.snapshot().language, "ru");

        let saved = DesktopConfig::load_from(&dir.join("config.json")).expect("saved config");
        assert_eq!(saved.language, "ru");

        assert_eq!(
            ctrl.handle_command(UiCommand::SetLanguage {
                language: "en".to_string()
            }),
            CommandOutcome::Handled
        );
        assert_eq!(ctrl.snapshot().language, "en");

        let saved = DesktopConfig::load_from(&dir.join("config.json")).expect("saved config");
        assert_eq!(saved.language, "en");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_controller(tag: &str) -> (Arc<NodeController>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("rhm-desktop-ctrl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let cfg = DesktopConfig {
            server_name: "test-node".to_string(),
            port: 0,
            tunnel_mode: TunnelMode::Localhost,
            workspace: dir.to_string_lossy().into_owned(),
            auto_start: false,
            ..DesktopConfig::default()
        };
        let ctrl = NodeController::new(cfg, path).expect("create controller");
        (ctrl, dir)
    }

    #[test]
    fn ipc_commands_mutate_state_and_persist_config() {
        let (ctrl, dir) = test_controller("mutate");

        assert_eq!(
            ctrl.handle_command(UiCommand::SetReadOnly { read_only: true }),
            CommandOutcome::Handled
        );
        assert_eq!(
            ctrl.handle_command(UiCommand::SetIsolation {
                mode: IsolationMode::Strict
            }),
            CommandOutcome::Handled
        );
        assert_eq!(
            ctrl.handle_command(UiCommand::SetRemoteControl { enabled: false }),
            CommandOutcome::Handled
        );

        let snap = ctrl.snapshot();
        assert!(snap.read_only);
        assert_eq!(snap.isolation, IsolationMode::Strict);
        assert!(!snap.remote_control);
        assert!(snap.qr_url_svg.contains("<svg"));
        assert!(snap.qr_json_svg.contains("<svg"));

        let saved = DesktopConfig::load_from(&dir.join("config.json")).expect("saved config");
        assert!(saved.read_only);
        assert_eq!(saved.isolation, IsolationMode::Strict);
        assert!(!saved.remote_control);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_serializes_cleanly_to_json() {
        let (ctrl, dir) = test_controller("json");
        let snap = ctrl.snapshot();
        let encoded = serde_json::to_string(&snap).expect("serialize snapshot");
        let decoded: serde_json::Value = serde_json::from_str(&encoded).expect("valid JSON");
        assert_eq!(decoded["node_name"], "test-node");
        assert_eq!(decoded["status"], "stopped");
        assert_eq!(decoded["status_label"], "STOPPED");
        assert_eq!(decoded["tunnel_verified"], false);
        assert!(decoded["mcp_endpoint"].as_str().unwrap().contains("/mcp"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailscale_funnel_stays_starting_until_verified() {
        let (ctrl, dir) = test_controller("ts-verify");
        assert_eq!(
            ctrl.handle_command(UiCommand::SetTunnelMode {
                mode: TunnelMode::TailscaleFunnel,
            }),
            CommandOutcome::Handled
        );

        {
            let mut view = lock(&ctrl.runtime);
            view.status = NodeStatus::Starting;
            view.tunnel_verified = false;
        }

        // Listening on local socket must keep TailscaleFunnel in Starting (yellow).
        ctrl.on_node_event(NodeEvent::Listening {
            addr: "127.0.0.1:18096".parse().unwrap(),
            server_name: "test-node".to_string(),
            auth_mode: "bearer".to_string(),
            bearer_token: Some("tok".to_string()),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert!(!snap.tunnel_verified);

        // NeedsHTTPS / NeedsFunnel auth URLs are surfaced while remaining Starting.
        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "NeedsHTTPS".to_string(),
        });
        ctrl.on_node_event(NodeEvent::TailscaleAuthUrl {
            url: "https://login.tailscale.com/admin/dns".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert_eq!(snap.tailscale_state.as_deref(), Some("NeedsHTTPS"));
        assert_eq!(
            snap.tailscale_auth_url.as_deref(),
            Some("https://login.tailscale.com/admin/dns")
        );

        // TailscaleReady sets public_url & "Verifying", but stays Starting (yellow).
        ctrl.on_node_event(NodeEvent::TailscaleReady {
            url: "https://test-node.tail123.ts.net".to_string(),
            mcp_url: "https://test-node.tail123.ts.net/mcp".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert!(!snap.tunnel_verified);
        assert_eq!(
            snap.public_url.as_deref(),
            Some("https://test-node.tail123.ts.net")
        );
        assert_eq!(snap.tailscale_state.as_deref(), Some("Verifying"));
        assert!(snap.tailscale_auth_url.is_none());

        // TailscaleState("Verified") flips tunnel_verified = true and status = Online (green).
        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "Verified".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Online);
        assert!(snap.tunnel_verified);
        assert_eq!(snap.tailscale_state.as_deref(), Some("Verified"));
        assert!(snap.tailscale_auth_url.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
