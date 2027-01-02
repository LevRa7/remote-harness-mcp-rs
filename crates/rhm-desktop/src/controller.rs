//! Cross-platform node lifecycle controller shared by the Windows GUI/tray shell
//! and unit tests.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rhm_core::orchestrator::config::{CliHarnessConfig, CliHarnessKind, MAX_PARALLEL_RUNS_CAP};
use rhm_core::orchestrator::runs::{RunAction, RunEvent, SubagentRunSummary};
use rhm_core::orchestrator::{self, ApiEndpointUpsert, HarnessUpdate};
use rhm_core::policy::NodePolicy;
use rhm_node::server::{EventCallback, NodeConfig, NodeEvent, NodeHandle};
use tokio::runtime::Runtime;

use crate::config::{normalize_language, DesktopConfig, IsolationMode, TunnelMode};
use crate::ipc::UiCommand;
use crate::qr::{build_client_config_json, build_mcp_endpoint_url, render_qr_svg};
use crate::state::{
    DesktopStateSnapshot, DesktopSubagentRun, LogEntry, NodeStatus, WorktreeDiffPreview,
};

const MAX_LOGS: usize = 9999;
/// Number of recent action summaries retained per run on each polling tick.
/// The complete action history is fetched only for the expanded run.
const DESKTOP_RUN_ACTIONS_TAIL: usize = 12;

fn compute_skills_sig() -> String {
    let cfg = rhm_core::tools_hub::load_config();
    let eff = rhm_core::tools_hub::effective_skills_dir(&cfg);
    let list = rhm_core::tools_hub::effective_skills(&cfg);
    let mut sig = format!(
        "{}:{}:{}:{}",
        rhm_core::tools_hub::state_revision(),
        eff.display(),
        cfg.mcp_servers.len(),
        cfg.imported_harnesses.len()
    );
    for s in list {
        sig.push('|');
        sig.push_str(&s.id);
        sig.push(':');
        sig.push(if s.enabled { '1' } else { '0' });
        sig.push(':');
        sig.push_str(&s.size_bytes.to_string());
    }
    sig
}

/// Callback fired whenever state changes so the UI & tray can re-render.
pub type StateChangedCallback = Arc<dyn Fn() + Send + Sync>;

/// Outcome returned by [`NodeController::handle_command`] for platform-specific
/// side effects (clipboard, folder picker, browser launch, app exit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    Handled,
    PickWorkspace,
    PickSkillsDir,
    PickGuiStorageDir,
    PickMcpFolder,
    OpenFolder { path: String },
    CopyText { label: String, text: String },
    OpenUrl { url: String },
    ShowMcpQr { payload_json: String },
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
    opentunnel_state: Option<String>,
    last_error: Option<String>,
    last_skills_sig: String,
    paused: bool,
    auth_mode: String,
    active_token: Option<String>,
    orchestrator_scanning: bool,
    orchestrator_fetching_models: bool,
    orchestrator_testing_endpoint: Option<String>,
    orchestrator_fetched_models: Vec<String>,
    orchestrator_fetched_models_for: Option<String>,
    orchestrator_toast: Option<String>,
    orchestrator_toast_seq: u64,
    last_orch_revision: u64,
    last_gui_agent_revision: u64,
    last_orch_output_notify: Option<Instant>,
    expanded_run_ids: HashSet<String>,
    last_worktree_diff: Option<WorktreeDiffPreview>,
    qr_url_cache: Option<(String, String)>,
    qr_json_cache: Option<(String, String)>,
}

/// Owns the embedded Tokio runtime, `NodeHandle`, persisted config, and logs.
pub struct NodeController {
    rt: Runtime,
    config: Mutex<DesktopConfig>,
    config_io_lock: Mutex<()>,
    config_path: PathBuf,
    runtime: Mutex<RuntimeView>,
    handle: Mutex<Option<NodeHandle>>,
    lifecycle_lock: Arc<tokio::sync::Mutex<()>>,
    logs: Mutex<VecDeque<LogEntry>>,
    next_log_id: AtomicU64,
    on_change: Mutex<Option<StateChangedCallback>>,
}

impl NodeController {
    pub fn new(mut config: DesktopConfig, config_path: PathBuf) -> anyhow::Result<Arc<Self>> {
        config.language = normalize_language(&config.language);
        rhm_core::hid_input::set_hid_config(rhm_core::hid_input::HidInputConfig {
            preference: config.hid_backend,
            allow_elevated_input: config.allow_elevated_input,
            broker_endpoint: None,
        });
        let effective_no_auth = config.no_auth && config.tunnel_mode == TunnelMode::Cloudflare;
        if !effective_no_auth {
            let _ = config.ensure_token();
        }
        let rt = Runtime::new()?;
        let initial_token = if effective_no_auth {
            None
        } else {
            config.token.clone()
        };
        let auth_mode = if effective_no_auth {
            "no-auth".to_string()
        } else {
            "bearer".to_string()
        };

        let controller = Arc::new(Self {
            rt,
            config: Mutex::new(config),
            config_io_lock: Mutex::new(()),
            config_path,
            runtime: Mutex::new(RuntimeView {
                status: NodeStatus::Stopped,
                auth_mode,
                active_token: initial_token,
                last_orch_revision: orchestrator::state_revision(),
                last_skills_sig: compute_skills_sig(),
                last_gui_agent_revision: rhm_core::gui_agent::state_revision(),
                ..RuntimeView::default()
            }),
            handle: Mutex::new(None),
            lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOGS)),
            next_log_id: AtomicU64::new(1),
            on_change: Mutex::new(None),
        });

        let weak = Arc::downgrade(&controller);
        orchestrator::set_event_hook(Some(Arc::new(move |event: RunEvent| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.on_orchestrator_event(event);
            }
        })));

        let weak_ts = Arc::downgrade(&controller);
        rhm_node::tailscale_plugin::register_plugin_listener(Arc::new(move || {
            if let Some(ctrl) = weak_ts.upgrade() {
                ctrl.notify_changed();
            }
        }));

        controller.push_log("INFO", "Remote Harness MCP desktop initialized");

        // Only auto-scan / refresh models in the background when Orchestrator Mode is enabled.
        if orchestrator::is_enabled() {
            if orchestrator::snapshot().cli_harnesses.is_empty() {
                lock(&controller.runtime).orchestrator_scanning = true;
                let ctrl = Arc::clone(&controller);
                std::thread::spawn(move || {
                    let _ = orchestrator::scan_harnesses();
                    lock(&ctrl.runtime).orchestrator_scanning = false;
                    ctrl.notify_changed();
                });
            } else {
                orchestrator::maybe_refresh_stale_models_async();
            }
        }
        rhm_core::gui_agent::probe_live_on_startup_if_needed();

        Ok(controller)
    }

    fn is_ru(&self) -> bool {
        lock(&self.config).language == "ru"
    }

    fn push_orchestrator_toast(&self, msg: impl Into<String>) {
        let mut view = lock(&self.runtime);
        view.orchestrator_toast_seq = view.orchestrator_toast_seq.wrapping_add(1);
        view.orchestrator_toast = Some(msg.into());
    }

    fn on_orchestrator_event(&self, event: RunEvent) {
        match event {
            RunEvent::Started(run) => {
                let model = run.model.as_deref().unwrap_or("default");
                self.push_log(
                    "ORCH",
                    format!(
                        "Started {} ({}/{}, {}): {}",
                        run.run_id,
                        run.target_id,
                        model,
                        run.role.as_str(),
                        run.prompt_summary
                    ),
                );
                self.notify_changed();
            }
            RunEvent::Output { .. } => {
                let should_notify = {
                    let mut view = lock(&self.runtime);
                    let now = Instant::now();
                    let ok = view
                        .last_orch_output_notify
                        .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(250));
                    if ok {
                        view.last_orch_output_notify = Some(now);
                    }
                    ok
                };
                if should_notify {
                    self.notify_changed();
                }
            }
            RunEvent::Finished(run) => {
                let model = run.model.as_deref().unwrap_or("default");
                let detail = run
                    .error
                    .as_deref()
                    .map(|e| format!(" — {e}"))
                    .or_else(|| run.exit_code.map(|c| format!(" (exit {c})")))
                    .unwrap_or_default();
                self.push_log(
                    "ORCH",
                    format!(
                        "Finished {} ({}/{}) [{} {}ms]{detail}",
                        run.run_id,
                        run.target_id,
                        model,
                        run.status.as_str(),
                        run.elapsed_ms
                    ),
                );
                self.notify_changed();
            }
        }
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
        self.push_log_entry(level, message.into(), None, false, None);
    }

    fn push_log_entry(
        &self,
        level: &str,
        message: String,
        details: Option<String>,
        running: bool,
        call_id: Option<u64>,
    ) {
        crate::logging::log_controller_event(level, &message, details.as_deref());
        let entry = LogEntry {
            id: self.next_log_id.fetch_add(1, Ordering::Relaxed),
            timestamp: format_wall_clock(),
            level: level.to_string(),
            message,
            details,
            running,
            call_id,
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
        let _io_guard = lock(&self.config_io_lock);
        if let Err(err) = cfg.save_to(&self.config_path) {
            self.push_log("WARN", format!("Failed to save config: {err}"));
        }
    }

    /// Start the embedded `rhm-node` server asynchronously.
    pub fn start_node(self: &Arc<Self>) {
        let lifecycle_lock = Arc::clone(&self.lifecycle_lock);
        let ctrl = Arc::clone(self);
        self.rt.spawn(async move {
            let _guard = lifecycle_lock.lock().await;
            ctrl.start_node_locked().await;
        });
    }

    async fn start_node_locked(self: &Arc<Self>) {
        if lock(&self.handle).is_some() {
            return;
        }
        rhm_core::node_tools::reset_paused_state();

        let cfg = {
            let mut cfg = lock(&self.config);
            cfg.onboarding_completed = true;
            let effective_no_auth = cfg.no_auth && cfg.tunnel_mode == TunnelMode::Cloudflare;
            if !effective_no_auth {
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
            rt_view.opentunnel_state = None;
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

        let ts_plugin_missing = cfg.tunnel_mode == TunnelMode::TailscaleFunnel
            && !rhm_node::tailscale_ffi::is_plugin_installed();
        if ts_plugin_missing {
            let mut rt_view = lock(&self.runtime);
            rt_view.tailscale_state = Some("NotInstalled".to_string());
            rt_view.tunnel_verified = false;
            rt_view.last_error = None;
            drop(rt_view);
            self.push_log(
                "INFO",
                "Tailscale Funnel plugin is not installed yet — click Install in the Tailscale Funnel tab to download it from GitHub Releases.",
            );
        }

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
            funnel: cfg.tunnel_mode == TunnelMode::TailscaleFunnel && !ts_plugin_missing,
            cloudflare: cfg.tunnel_mode == TunnelMode::Cloudflare,
            opentunnel: cfg.tunnel_mode == TunnelMode::OpenTunnel,
            token_file,
            state_dir: Some(state_dir),
        };

        let weak = Arc::downgrade(self);
        let on_event: EventCallback = Arc::new(move |event: NodeEvent| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.on_node_event(event);
            }
        });

        match rhm_node::server::start_node(node_cfg, Some(on_event)).await {
            Ok(handle) => {
                handle.set_language(&cfg.language);
                handle.set_remote_control(cfg.remote_control);
                handle.set_sandbox(cfg.isolation.is_enabled(), cfg.isolation.has_network());
                let bound_port = handle.local_addr().port();
                let auth_mode = handle.auth_mode().to_string();
                let bearer = handle.bearer_token().map(str::to_string);
                let cf_url = handle.cloudflare_url().map(str::to_string);

                *lock(&self.handle) = Some(handle);
                {
                    let mut view = lock(&self.runtime);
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
                        TunnelMode::TailscaleFunnel | TunnelMode::OpenTunnel => {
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
                self.notify_changed();
            }
            Err(err) => {
                {
                    let mut view = lock(&self.runtime);
                    view.status = NodeStatus::Error;
                    view.last_error = Some(err.to_string());
                }
                self.push_log("ERROR", format!("Failed to start node: {err}"));
                self.notify_changed();
            }
        }
    }

    /// Gracefully stop the embedded `rhm-node` server asynchronously.
    pub fn stop_node(self: &Arc<Self>) {
        let lifecycle_lock = Arc::clone(&self.lifecycle_lock);
        let ctrl = Arc::clone(self);
        self.rt.spawn(async move {
            let _guard = lifecycle_lock.lock().await;
            ctrl.stop_node_locked().await;
        });
    }

    async fn stop_node_locked(&self) {
        let handle = lock(&self.handle).take();
        if let Some(handle) = handle {
            self.push_log("INFO", "Stopping node...");
            if let Err(err) = handle.shutdown().await {
                self.push_log("WARN", format!("Node shutdown warning: {err}"));
            }
        }
        rhm_core::node_tools::reset_paused_state();
        {
            let mut view = lock(&self.runtime);
            view.status = NodeStatus::Stopped;
            view.public_url = None;
            view.tunnel_verified = false;
            view.tailscale_auth_url = None;
            view.tailscale_state = None;
            view.cloudflare_edge = None;
            view.opentunnel_state = None;
            view.paused = false;
        }
        self.notify_changed();
    }

    /// Stop the running node (if any) and start a fresh instance.
    pub fn restart_node(self: &Arc<Self>) {
        let lifecycle_lock = Arc::clone(&self.lifecycle_lock);
        let ctrl = Arc::clone(self);
        self.push_log("INFO", "Restarting node...");
        self.rt.spawn(async move {
            let _guard = lifecycle_lock.lock().await;
            ctrl.stop_node_locked().await;
            ctrl.start_node_locked().await;
        });
    }

    /// Synchronous shutdown used when the desktop application exits.
    pub fn shutdown_blocking(&self) {
        let _ = rhm_core::gui_agent::stop_local_runtime();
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
                        TunnelMode::TailscaleFunnel | TunnelMode::OpenTunnel => {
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
                    view.last_error = None;
                    if !matches!(view.status, NodeStatus::Paused | NodeStatus::Stopped) {
                        view.status = NodeStatus::Online;
                    }
                }
                self.push_log(
                    "INFO",
                    format!("Cloudflare Tunnel ready: {url} (edge {edge})"),
                );
            }
            NodeEvent::OpenTunnelStarting => {
                {
                    let mut view = lock(&self.runtime);
                    view.opentunnel_state = Some("Starting...".to_string());
                    view.last_error = None;
                }
                self.push_log("INFO", "Starting OpenTunnel blind TLS bridge...");
            }
            NodeEvent::OpenTunnelState { state } => {
                {
                    let mut view = lock(&self.runtime);
                    view.opentunnel_state = Some(state.clone());
                }
                self.push_log("INFO", format!("OpenTunnel: {state}"));
            }
            NodeEvent::OpenTunnelReady { url, .. } => {
                {
                    let mut view = lock(&self.runtime);
                    view.public_url = Some(url.clone());
                    view.opentunnel_state = Some("Connected".to_string());
                    view.tunnel_verified = true;
                    view.last_error = None;
                    if !matches!(view.status, NodeStatus::Paused | NodeStatus::Stopped) {
                        view.status = NodeStatus::Online;
                    }
                }
                self.push_log("INFO", format!("OpenTunnel ready: {url}"));
            }
            NodeEvent::OpenTunnelError { message } => {
                {
                    let mut view = lock(&self.runtime);
                    view.opentunnel_state = Some("Error".to_string());
                    view.last_error = Some(message.clone());
                    if !matches!(view.status, NodeStatus::Stopped) {
                        view.status = NodeStatus::Error;
                    }
                }
                self.push_log("ERROR", format!("OpenTunnel error: {message}"));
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
                let mut is_unverified = false;
                {
                    let mut view = lock(&self.runtime);
                    view.tailscale_state = Some(state.clone());
                    if state == "Running" || state == "Verifying" {
                        view.tailscale_auth_url = None;
                    } else if state == "Verified" {
                        view.tunnel_verified = true;
                        view.tailscale_auth_url = None;
                        view.last_error = None;
                        if !matches!(view.status, NodeStatus::Paused | NodeStatus::Stopped) {
                            view.status = NodeStatus::Online;
                        }
                    } else if state == "Unverified" {
                        // Hairpin-NAT networks often block self-probing of the public Funnel URL;
                        // mark the tunnel and credentials ready so users are not stuck in Starting/Error.
                        view.tunnel_verified = true;
                        view.tailscale_auth_url = None;
                        view.last_error = None;
                        if !matches!(view.status, NodeStatus::Paused | NodeStatus::Stopped) {
                            view.status = NodeStatus::Online;
                        }
                        is_unverified = true;
                    }
                }
                if is_unverified {
                    self.push_log(
                        "WARN",
                        "Tailscale Funnel self-verification returned Unverified (likely hairpin NAT); node marked online",
                    );
                } else {
                    self.push_log("DEBUG", format!("Tailscale state: {state}"));
                }
            }
            NodeEvent::TailscaleAuthUrl { url } => {
                if url.trim().is_empty() {
                    let mut view = lock(&self.runtime);
                    view.tailscale_auth_url = None;
                } else {
                    {
                        let mut view = lock(&self.runtime);
                        view.tailscale_auth_url = Some(url.clone());
                    }
                    self.push_log("WARN", format!("Tailscale login required: {url}"));
                }
            }
            NodeEvent::TailscaleReady { url, .. } => {
                {
                    let mut view = lock(&self.runtime);
                    view.public_url = Some(url.clone());
                    view.tailscale_auth_url = None;
                    view.last_error = None;
                    if !view.tunnel_verified {
                        view.tailscale_state = Some("Verifying".to_string());
                    }
                    if !matches!(view.status, NodeStatus::Paused | NodeStatus::Stopped) {
                        view.status = if view.tunnel_verified {
                            NodeStatus::Online
                        } else {
                            NodeStatus::Starting
                        };
                    }
                }
                self.push_log("INFO", format!("Tailscale Funnel ready: {url}"));
            }
            NodeEvent::TailscaleError { message } => {
                {
                    let mut view = lock(&self.runtime);
                    view.status = NodeStatus::Error;
                    view.tunnel_verified = false;
                    view.tailscale_auth_url = None;
                    view.last_error = Some(message.clone());
                    view.tailscale_state = Some("Error".to_string());
                }
                self.push_log("ERROR", format!("Tailscale Funnel error: {message}"));
            }
            NodeEvent::ToolCallStarted {
                call_id,
                tool,
                args_summary,
                args_full,
            } => {
                let label = human_tool_label(&tool);
                let args_trimmed = args_summary.trim();
                let message = if args_trimmed.is_empty() {
                    format!("{label} — running...")
                } else {
                    format!("{label} · {args_trimmed} — running...")
                };
                let details = Some(format!(
                    "Tool: {tool}\nStatus: RUNNING\n\nArguments:\n{args_full}"
                ));
                self.push_log_entry("RUN", message, details, true, Some(call_id));
            }
            NodeEvent::ToolCall {
                call_id,
                tool,
                args_summary,
                args_full,
                result_summary,
                result_full,
                ok,
                elapsed_ms,
            } => {
                let level = if ok { "MCP" } else { "ERROR" };
                let label = human_tool_label(&tool);
                let args_trimmed = args_summary.trim();
                let message = if args_trimmed.is_empty() {
                    format!("{label} [{elapsed_ms}ms] → {result_summary}")
                } else {
                    format!("{label} · {args_trimmed} [{elapsed_ms}ms] → {result_summary}")
                };
                let status = if ok { "OK" } else { "ERROR" };
                let details = Some(format!(
                    "Tool: {tool}\nStatus: {status} ({elapsed_ms}ms)\n\nArguments:\n{args_full}\n\nResult:\n{result_full}"
                ));
                let mut logs = lock(&self.logs);
                if let Some(existing) = logs.iter_mut().rev().find(|e| e.call_id == Some(call_id)) {
                    existing.level = level.to_string();
                    existing.running = false;
                    existing.message = message;
                    existing.details = details;
                } else {
                    if logs.len() >= MAX_LOGS {
                        logs.pop_front();
                    }
                    logs.push_back(LogEntry {
                        id: self.next_log_id.fetch_add(1, Ordering::Relaxed),
                        timestamp: format_wall_clock(),
                        level: level.to_string(),
                        message,
                        details,
                        running: false,
                        call_id: Some(call_id),
                    });
                }
            }
            NodeEvent::Stopped => {
                {
                    let mut view = lock(&self.runtime);
                    view.status = NodeStatus::Stopped;
                    view.public_url = None;
                    view.tunnel_verified = false;
                    view.tailscale_auth_url = None;
                    view.tailscale_state = None;
                    view.opentunnel_state = None;
                }
                self.push_log("INFO", "Node stopped");
            }
        }
        self.notify_changed();
    }

    /// Poll live counters and remote `node_control` changes from `NodeHandle`.
    /// Returns `true` when any visible field changed.
    pub fn sync_from_node(&self) -> bool {
        let mut changed = false;

        // Check orchestrator revision & live running subagents even when the
        // embedded HTTP node isn't started yet. Use lightweight `health_summary`
        // (backed by `RunManager::counts()`) instead of cloning up to 64 full
        // `SubagentRunSnapshot` structs every second.
        let skills_sig = compute_skills_sig();
        {
            let mut view = lock(&self.runtime);
            if view.last_skills_sig != skills_sig {
                view.last_skills_sig = skills_sig;
                changed = true;
            }
        }
        let orch_rev = orchestrator::state_revision();
        let gui_rev = rhm_core::gui_agent::state_revision();
        let gui_busy = matches!(
            rhm_core::gui_agent::runtime_status_snapshot()
                .state
                .as_str(),
            "downloading_runtime" | "downloading_model" | "starting"
        );
        let mut gui_rev_changed = false;
        {
            let mut view = lock(&self.runtime);
            if view.last_gui_agent_revision != gui_rev || gui_busy {
                if view.last_gui_agent_revision != gui_rev {
                    gui_rev_changed = true;
                }
                view.last_gui_agent_revision = gui_rev;
                changed = true;
            }
        }
        if gui_rev_changed {
            if let Some(handle) = lock(&self.handle).as_ref() {
                handle.notify_tools_list_changed();
            }
        }
        let has_active_runs = has_active_runs_in_summary(&orchestrator::health_summary());
        {
            let mut view = lock(&self.runtime);
            if view.last_orch_revision != orch_rev {
                view.last_orch_revision = orch_rev;
                changed = true;
            }
        }
        if has_active_runs {
            changed = true;
        }

        let (calls, snap) = {
            let guard = lock(&self.handle);
            let Some(handle) = guard.as_ref() else {
                return changed;
            };
            (handle.tool_calls_count(), handle.runtime_snapshot())
        };
        let (read_only, workspace, paused, remote_control, sb_enabled, sb_network) = snap;
        let workspace_str = workspace.to_string_lossy().into_owned();
        let isolation = IsolationMode::from_flags(sb_enabled, sb_network);

        let mut cfg_changed = false;
        let tunnel_mode = {
            let mut cfg = lock(&self.config);
            if cfg.read_only != read_only {
                cfg.read_only = read_only;
                cfg_changed = true;
            }
            if cfg.workspace != workspace_str {
                cfg.workspace = workspace_str;
                cfg_changed = true;
            }
            if cfg.remote_control != remote_control {
                cfg.remote_control = remote_control;
                cfg_changed = true;
            }
            if cfg.isolation != isolation {
                cfg.isolation = isolation;
                cfg_changed = true;
            }
            if cfg_changed {
                self.persist_config(&cfg);
                changed = true;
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
            UiCommand::ToolsPickSkillsDir => CommandOutcome::PickSkillsDir,
            UiCommand::GuiPickStorageDir => CommandOutcome::PickGuiStorageDir,
            UiCommand::ToolsPickMcpFolder => CommandOutcome::PickMcpFolder,
            UiCommand::ToolsRegenerateMcpKey { id } => {
                match rhm_core::tools_hub::regenerate_mcp_api_key(&id) {
                    Ok(_) => {
                        self.push_log("TOOLS", format!("Regenerated API key for MCP '{id}'"));
                        self.push_orchestrator_toast(format!("API key regenerated for '{id}'"));
                    }
                    Err(err) => {
                        self.push_log(
                            "ERROR",
                            format!("Regenerate API key for '{id}' failed: {err}"),
                        );
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsMcpQr { id } => {
                let tools_cfg = rhm_core::tools_hub::load_config();
                let effective = rhm_core::tools_hub::effective_mcp_servers(&tools_cfg);
                let Some(srv) = effective.iter().find(|s| s.id == id) else {
                    self.push_orchestrator_toast(format!("MCP server '{id}' not found"));
                    self.notify_changed();
                    return CommandOutcome::Handled;
                };
                let (base_origin, _) = {
                    let cfg = lock(&self.config);
                    let view = lock(&self.runtime);
                    let port = view.bound_port.unwrap_or(cfg.port);
                    let origin = view
                        .public_url
                        .clone()
                        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
                    (origin, port)
                };
                let endpoint_url = format!("{}/mcp/{}", base_origin.trim_end_matches('/'), srv.id);
                let full_url = if srv.api_key.is_empty() {
                    endpoint_url.clone()
                } else {
                    format!("{endpoint_url}?token={}", srv.api_key)
                };
                let client_json = serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        srv.id.clone(): {
                            "url": endpoint_url,
                            "headers": {
                                "Authorization": format!("Bearer {}", srv.api_key)
                            }
                        }
                    }
                }))
                .unwrap_or_default();
                let url_svg = render_qr_svg(&full_url).unwrap_or_default();
                let json_svg = render_qr_svg(&client_json).unwrap_or_default();
                let payload_json = serde_json::json!({
                    "id": srv.id,
                    "name": srv.name,
                    "endpoint_url": endpoint_url,
                    "url": full_url,
                    "json": client_json,
                    "url_svg": url_svg,
                    "json_svg": json_svg,
                })
                .to_string();
                CommandOutcome::ShowMcpQr { payload_json }
            }
            UiCommand::InstallTailscalePlugin => {
                let ctrl = Arc::clone(self);
                let is_ru = self.is_ru();
                self.push_log(
                    "INFO",
                    "Downloading Tailscale Funnel plugin from GitHub Releases...",
                );
                let res = rhm_node::tailscale_plugin::start_plugin_install(Some(Arc::new(
                    move |outcome| {
                        match outcome {
                            Ok(path) => {
                                ctrl.push_log(
                                    "INFO",
                                    format!(
                                        "Tailscale Funnel plugin installed at {}",
                                        path.display()
                                    ),
                                );
                                ctrl.push_orchestrator_toast(if is_ru {
                                    "Модуль Tailscale Funnel установлен"
                                } else {
                                    "Tailscale Funnel plugin installed"
                                });
                                let is_ts_mode =
                                    lock(&ctrl.config).tunnel_mode == TunnelMode::TailscaleFunnel;
                                if is_ts_mode {
                                    let is_running = lock(&ctrl.handle).is_some();
                                    if is_running {
                                        ctrl.restart_node();
                                    } else {
                                        ctrl.start_node();
                                    }
                                }
                            }
                            Err(err) => {
                                ctrl.push_log(
                                    "ERROR",
                                    format!("Tailscale Funnel plugin installation failed: {err}"),
                                );
                                ctrl.push_orchestrator_toast(if is_ru {
                                    format!("Ошибка установки Tailscale Funnel: {err}")
                                } else {
                                    format!("Tailscale Funnel install failed: {err}")
                                });
                            }
                        }
                        ctrl.notify_changed();
                    },
                )));
                if let Err(err) = res {
                    self.push_log("WARN", format!("Tailscale Funnel install: {err}"));
                    self.push_orchestrator_toast(err);
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::TailscaleLogout => {
                let lifecycle_lock = Arc::clone(&self.lifecycle_lock);
                let ctrl = Arc::clone(self);
                let state_dir = DesktopConfig::app_data_dir().join(".tsnet-state");
                self.push_log("INFO", "Signing out of Tailscale Funnel...");
                self.rt.spawn(async move {
                    let _guard = lifecycle_lock.lock().await;
                    let was_running = lock(&ctrl.handle).is_some();
                    ctrl.stop_node_locked().await;
                    let dir_clone = state_dir.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        rhm_node::tailscale_ffi::logout_funnel(Some(&dir_clone))
                    })
                    .await;
                    match res {
                        Ok(Ok(())) => {
                            ctrl.push_log("INFO", "Signed out of Tailscale (local state cleared)");
                            ctrl.push_orchestrator_toast("Signed out of Tailscale");
                            let is_ts_mode =
                                lock(&ctrl.config).tunnel_mode == TunnelMode::TailscaleFunnel;
                            if was_running && is_ts_mode {
                                ctrl.start_node_locked().await;
                            }
                        }
                        Ok(Err(err)) => {
                            ctrl.push_log("ERROR", format!("Tailscale sign-out failed: {err}"));
                            ctrl.push_orchestrator_toast(format!("Sign-out failed: {err}"));
                        }
                        Err(err) => {
                            ctrl.push_log(
                                "ERROR",
                                format!("Tailscale sign-out task failed: {err}"),
                            );
                            ctrl.push_orchestrator_toast("Tailscale sign-out failed");
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::ToolsOpenSkillsDir => {
                let eff =
                    rhm_core::tools_hub::effective_skills_dir(&rhm_core::tools_hub::load_config());
                CommandOutcome::OpenFolder {
                    path: eff.to_string_lossy().into_owned(),
                }
            }
            UiCommand::ToolsUpsertMcp {
                id,
                name,
                transport,
                enabled,
                command,
                args,
                env,
                cwd,
                url,
                headers,
            } => {
                let tr = if transport.eq_ignore_ascii_case("http")
                    || transport.eq_ignore_ascii_case("sse")
                {
                    rhm_core::tools_hub::McpTransport::Http
                } else {
                    rhm_core::tools_hub::McpTransport::Stdio
                };
                match rhm_core::tools_hub::upsert_mcp_server(rhm_core::tools_hub::LocalMcpServer {
                    id,
                    name,
                    transport: tr,
                    enabled,
                    expose_mode: rhm_core::tools_hub::McpExposeMode::default(),
                    command,
                    args,
                    env,
                    cwd,
                    url,
                    headers,
                    api_key: String::new(),
                    source: None,
                }) {
                    Ok(saved) => {
                        let slug = saved.id.clone();
                        if let Some(h) = lock(&self.handle).as_ref() {
                            self.rt.block_on(h.stop_mcp_proxy(&slug));
                        }
                        self.push_log("TOOLS", format!("Saved local MCP server '{}'", saved.id));
                        self.push_orchestrator_toast(format!("MCP server '{}' saved", saved.name));
                    }
                    Err(err) => {
                        self.push_log("ERROR", format!("Save MCP server failed: {err}"));
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsToggleMcp { id, enabled } => {
                match rhm_core::tools_hub::set_mcp_enabled(&id, enabled) {
                    Ok(_) => {
                        if !enabled {
                            let slug = id.clone();
                            if let Some(h) = lock(&self.handle).as_ref() {
                                self.rt.block_on(h.stop_mcp_proxy(&slug));
                            }
                        }
                        self.push_log(
                            "TOOLS",
                            format!(
                                "MCP '{}' {}",
                                id,
                                if enabled { "enabled" } else { "disabled" }
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log("ERROR", format!("Toggle MCP '{}' failed: {err}", id));
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsDeleteMcp { id } => {
                let slug = id.clone();
                if let Some(h) = lock(&self.handle).as_ref() {
                    self.rt.block_on(h.stop_mcp_proxy(&slug));
                }
                match rhm_core::tools_hub::delete_mcp_server(&id) {
                    Ok(()) => {
                        self.push_log("TOOLS", format!("Deleted local MCP server '{id}'"));
                        self.push_orchestrator_toast(format!("MCP server '{id}' deleted"));
                    }
                    Err(err) => {
                        self.push_log("ERROR", format!("Delete MCP '{id}' failed: {err}"));
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsSetSkillsDir { path } => {
                match rhm_core::tools_hub::set_skills_dir(path) {
                    Ok(eff) => {
                        self.push_log("TOOLS", format!("Skills dir set to {}", eff.display()));
                        self.push_orchestrator_toast(format!("Skills dir: {}", eff.display()));
                    }
                    Err(err) => {
                        self.push_log("ERROR", format!("Set skills dir failed: {err}"));
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsToggleSkill { id, enabled } => {
                if let Err(err) = rhm_core::tools_hub::set_skill_enabled(&id, enabled) {
                    self.push_log("ERROR", format!("Toggle skill '{id}' failed: {err}"));
                    self.push_orchestrator_toast(format!("Error: {err}"));
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsToggleHarnessImport { harness, enabled } => {
                match rhm_core::tools_hub::set_harness_import_enabled(&harness, enabled) {
                    Ok(summary) => {
                        if !enabled {
                            if let Some(h) = lock(&self.handle).as_ref() {
                                for m in &summary.mcp_servers {
                                    self.rt.block_on(h.stop_mcp_proxy(&m.id));
                                }
                            }
                        }
                        self.push_log(
                            "TOOLS",
                            format!(
                                "Harness import '{}' {} ({} MCP, {} skills)",
                                summary.name,
                                if enabled { "enabled" } else { "disabled" },
                                summary.mcp_count,
                                summary.skill_count
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log(
                            "ERROR",
                            format!("Toggle harness import '{}' failed: {err}", harness),
                        );
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsRefreshHarnesses => {
                let harnesses = rhm_core::harness_import::discover_all_harnesses();
                let installed = harnesses.iter().filter(|h| h.installed).count();
                let mcps: usize = harnesses.iter().map(|h| h.mcp_servers.len()).sum();
                let skills: usize = harnesses.iter().map(|h| h.skills.len()).sum();
                self.push_log(
                    "TOOLS",
                    format!(
                        "Refreshed harnesses: {installed} installed, {mcps} MCP, {skills} skills"
                    ),
                );
                self.push_orchestrator_toast(format!(
                    "Harnesses refreshed: {installed} installed ({mcps} MCP, {skills} skills)"
                ));
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ToolsDeleteSkill { id } => {
                match rhm_core::tools_hub::delete_skill(&id) {
                    Ok(()) => {
                        self.push_log("TOOLS", format!("Deleted skill '{id}'"));
                        self.push_orchestrator_toast(format!("Skill '{id}' deleted"));
                    }
                    Err(err) => {
                        self.push_log("ERROR", format!("Delete skill '{id}' failed: {err}"));
                        self.push_orchestrator_toast(format!("Error: {err}"));
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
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
            UiCommand::SetHidBackend { preference } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.hid_backend = preference;
                    self.persist_config(&cfg);
                }
                rhm_core::hid_input::set_input_backend_preference(preference);
                self.push_log(
                    "INFO",
                    format!(
                        "HID input backend preference set to {}",
                        preference.as_str()
                    ),
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetAllowElevatedInput { enabled } => {
                {
                    let mut cfg = lock(&self.config);
                    cfg.allow_elevated_input = enabled;
                    self.persist_config(&cfg);
                }
                rhm_core::hid_input::set_allow_elevated_input(enabled);
                self.push_log(
                    if enabled { "WARN" } else { "INFO" },
                    if enabled {
                        "Local policy: elevated window input via HID driver ENABLED"
                    } else {
                        "Local policy: elevated window input via HID driver disabled"
                    },
                );
                self.notify_changed();
                #[cfg(all(windows, not(test)))]
                if enabled && !rhm_core::hid_input::current_hid_status().broker_reachable {
                    let ctrl = Arc::clone(self);
                    ctrl.push_orchestrator_toast(
                        "Requesting Administrator (UAC) permission to start HID Input Broker...",
                    );
                    std::thread::spawn(move || match install_or_start_hid_driver_elevated() {
                        Ok(msg) => {
                            ctrl.push_log("INFO", &msg);
                            ctrl.push_orchestrator_toast(msg);
                            ctrl.notify_changed();
                        }
                        Err(err) => {
                            {
                                let mut cfg = lock(&ctrl.config);
                                cfg.allow_elevated_input = false;
                                ctrl.persist_config(&cfg);
                            }
                            rhm_core::hid_input::set_allow_elevated_input(false);
                            ctrl.push_log("WARN", format!("HID broker start failed: {err}"));
                            ctrl.push_orchestrator_toast(format!(
                                "HID broker not started (elevated input off): {err}"
                            ));
                            ctrl.notify_changed();
                        }
                    });
                }
                CommandOutcome::Handled
            }
            UiCommand::RefreshHidStatus => {
                let status = rhm_core::hid_input::current_hid_status();
                let pref = lock(&self.config).hid_backend;
                let msg = if status.active_backend == "hid_driver" {
                    if status.broker_mode.as_deref() == Some("elevated_sendinput") {
                        "HID Check: Elevated Broker Active (UAC/Admin windows supported)"
                            .to_string()
                    } else {
                        "HID Check: Hardware HID Driver Active".to_string()
                    }
                } else if status.active_backend == "unavailable" {
                    format!(
                        "HID Check: Unavailable — {}",
                        status
                            .detail
                            .as_deref()
                            .unwrap_or("driver/broker not reachable")
                    )
                } else if pref == rhm_core::hid_input::InputBackendPreference::OsApiOnly {
                    "HID Check: OS API Only (forced by local setting)".to_string()
                } else {
                    "HID Check: Not Installed (using OS API fallback)".to_string()
                };
                self.push_orchestrator_toast(msg);
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::InstallOrStartHidDriver => {
                let ctrl = Arc::clone(self);
                ctrl.push_orchestrator_toast(
                    "Requesting Administrator (UAC) permission to install/start HID broker...",
                );
                std::thread::spawn(move || match install_or_start_hid_driver_elevated() {
                    Ok(msg) => {
                        // If the user previously forced OS API only, switch back to Auto so
                        // the newly started elevated broker activates immediately.
                        {
                            let mut cfg = lock(&ctrl.config);
                            if cfg.hid_backend
                                == rhm_core::hid_input::InputBackendPreference::OsApiOnly
                            {
                                cfg.hid_backend = rhm_core::hid_input::InputBackendPreference::Auto;
                                ctrl.persist_config(&cfg);
                                rhm_core::hid_input::set_input_backend_preference(
                                    rhm_core::hid_input::InputBackendPreference::Auto,
                                );
                            }
                        }
                        ctrl.push_log("INFO", &msg);
                        ctrl.push_orchestrator_toast(msg);
                        ctrl.notify_changed();
                    }
                    Err(err) => {
                        ctrl.push_log("WARN", format!("HID broker install/start failed: {err}"));
                        ctrl.push_orchestrator_toast(format!("HID broker error: {err}"));
                        ctrl.notify_changed();
                    }
                });
                CommandOutcome::Handled
            }
            UiCommand::SetTunnelMode { mode } => {
                let is_running = lock(&self.handle).is_some();
                {
                    let mut cfg = lock(&self.config);
                    cfg.tunnel_mode = mode;
                    cfg.onboarding_completed = true;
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
            UiCommand::SelectTunnelAndStart { mode } => {
                let is_running = lock(&self.handle).is_some();
                {
                    let mut cfg = lock(&self.config);
                    cfg.tunnel_mode = mode;
                    cfg.onboarding_completed = true;
                    if mode != TunnelMode::Cloudflare {
                        cfg.no_auth = false;
                    }
                    self.persist_config(&cfg);
                }
                self.push_log(
                    "INFO",
                    format!("Selected connection mode: {}", mode.label()),
                );
                self.notify_changed();
                if is_running {
                    self.restart_node();
                } else {
                    self.start_node();
                }
                CommandOutcome::Handled
            }
            UiCommand::SetNoAuth { no_auth } => {
                let effective_no_auth = {
                    let mut cfg = lock(&self.config);
                    cfg.no_auth = no_auth;
                    let effective_no_auth = no_auth && cfg.tunnel_mode == TunnelMode::Cloudflare;
                    if !effective_no_auth {
                        let _ = cfg.ensure_token();
                    }
                    self.persist_config(&cfg);
                    effective_no_auth
                };
                self.push_log(
                    "INFO",
                    if effective_no_auth {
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
            UiCommand::SetTheme { theme } => {
                if theme.is_object() {
                    let should_save = {
                        let mut cfg = lock(&self.config);
                        if cfg.theme.as_ref() == Some(&theme) {
                            false
                        } else {
                            cfg.theme = Some(theme);
                            true
                        }
                    };
                    if should_save {
                        let ctrl = Arc::clone(self);
                        self.rt.spawn_blocking(move || {
                            let cfg = lock(&ctrl.config).clone();
                            ctrl.persist_config(&cfg);
                        });
                    }
                }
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
            UiCommand::SetOrchestratorEnabled { enabled } => {
                match orchestrator::set_enabled(enabled) {
                    Ok(snap) => {
                        self.push_log(
                            "ORCH",
                            if enabled {
                                "Orchestrator Mode enabled"
                            } else {
                                "Orchestrator Mode disabled"
                            },
                        );
                        if enabled {
                            if snap.cli_harnesses.is_empty() {
                                let should_scan = {
                                    let mut view = lock(&self.runtime);
                                    if view.orchestrator_scanning {
                                        false
                                    } else {
                                        view.orchestrator_scanning = true;
                                        true
                                    }
                                };
                                if should_scan {
                                    let ctrl = Arc::clone(self);
                                    std::thread::spawn(move || {
                                        let _ = orchestrator::scan_harnesses();
                                        {
                                            let mut view = lock(&ctrl.runtime);
                                            view.orchestrator_scanning = false;
                                        }
                                        ctrl.notify_changed();
                                    });
                                }
                            } else {
                                orchestrator::maybe_refresh_stale_models_async();
                            }
                        }
                    }
                    Err(err) => {
                        self.push_log("WARN", format!("[ORCH] Failed to toggle mode: {err}"));
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetOrchestratorMaxParallelRuns { max_parallel_runs } => {
                let clamped = max_parallel_runs.clamp(1, MAX_PARALLEL_RUNS_CAP);
                match orchestrator::update_settings(Some(clamped), None, None, None, None) {
                    Ok(snap) => {
                        lock(&self.runtime).last_orch_revision = snap.state_revision;
                        self.push_log(
                            "ORCH",
                            format!(
                                "Max parallel subagent runs set to {}",
                                snap.max_parallel_runs
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to update max_parallel_runs: {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetOrchestratorEnforcementMode { enforcement_mode } => {
                match orchestrator::update_settings(None, None, None, None, Some(enforcement_mode))
                {
                    Ok(snap) => {
                        lock(&self.runtime).last_orch_revision = snap.state_revision;
                        self.push_log(
                            "ORCH",
                            format!(
                                "Orchestrator enforcement mode set to {}",
                                snap.enforcement_mode.as_str()
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to update enforcement_mode: {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ScanHarnesses => {
                let already_scanning = {
                    let mut view = lock(&self.runtime);
                    if view.orchestrator_scanning {
                        true
                    } else {
                        view.orchestrator_scanning = true;
                        false
                    }
                };
                if !already_scanning {
                    self.push_log("ORCH", "Scanning machine for installed CLI harnesses...");
                    self.notify_changed();
                    let ctrl = Arc::clone(self);
                    std::thread::spawn(move || {
                        let res = orchestrator::scan_harnesses();
                        {
                            let mut view = lock(&ctrl.runtime);
                            view.orchestrator_scanning = false;
                        }
                        match res {
                            Ok(snap) => {
                                let detected =
                                    snap.cli_harnesses.iter().filter(|h| h.detected).count();
                                ctrl.push_log(
                                    "ORCH",
                                    format!("Scan complete: {detected} CLI harness(es) detected"),
                                );
                                let msg = if ctrl.is_ru() {
                                    format!("Сканирование завершено: найдено CLI ({detected})")
                                } else {
                                    format!("Scan complete: {detected} CLI harness(es) detected")
                                };
                                ctrl.push_orchestrator_toast(msg);
                            }
                            Err(err) => {
                                ctrl.push_log("WARN", format!("[ORCH] Harness scan failed: {err}"));
                                ctrl.push_orchestrator_toast(err);
                            }
                        }
                        ctrl.notify_changed();
                    });
                }
                CommandOutcome::Handled
            }
            UiCommand::UpdateHarness {
                id,
                enabled,
                allowed_models,
                default_model,
                role,
            } => {
                let patch = HarnessUpdate {
                    enabled: Some(enabled),
                    allowed_models: Some(allowed_models),
                    default_model: Some(default_model),
                    role: Some(role),
                    ..HarnessUpdate::default()
                };
                match orchestrator::update_harness(&id, patch) {
                    Ok(_) => {
                        self.push_log(
                            "ORCH",
                            format!(
                                "Updated CLI harness '{id}' (enabled={enabled}, role={})",
                                role.as_str()
                            ),
                        );
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to update harness '{id}': {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::AddCustomHarness {
                name,
                command,
                args_template,
                models,
                role,
                prompt_via_stdin,
            } => {
                let current = orchestrator::snapshot();
                let existing_ids: Vec<&str> = current
                    .cli_harnesses
                    .iter()
                    .map(|h| h.id.as_str())
                    .collect();
                let id = slugify_id(&name, "custom-cli", &existing_ids);
                let cleaned_models: Vec<String> = models
                    .into_iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect();
                let default_model = cleaned_models.first().cloned();
                let cfg = CliHarnessConfig {
                    id: id.clone(),
                    name: name.trim().to_string(),
                    kind: CliHarnessKind::Custom,
                    enabled: true,
                    command: command.trim().to_string(),
                    version: None,
                    detected: true,
                    is_custom: true,
                    source: rhm_core::orchestrator::config::HarnessSource::Custom,
                    args_template,
                    prompt_via_stdin,
                    providers: Vec::new(),
                    discovered_models: cleaned_models.clone(),
                    models_updated_at_unix_ms: None,
                    allowed_models: cleaned_models,
                    default_model,
                    role,
                    mutates_workspace: true,
                    blocked_patterns: Vec::new(),
                };
                match orchestrator::add_custom_harness(cfg) {
                    Ok(_) => {
                        self.push_log("ORCH", format!("Added custom CLI harness '{id}'"));
                        let msg = if self.is_ru() {
                            format!("Добавлен CLI-агент: {id}")
                        } else {
                            format!("Added custom CLI harness: {id}")
                        };
                        self.push_orchestrator_toast(msg);
                    }
                    Err(err) => {
                        self.push_log("WARN", format!("[ORCH] Failed to add custom CLI: {err}"));
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::DeleteCustomHarness { id } => {
                match orchestrator::delete_custom_harness(&id) {
                    Ok(_) => {
                        self.push_log("ORCH", format!("Deleted custom CLI harness '{id}'"));
                        let msg = if self.is_ru() {
                            format!("Удалён CLI-агент: {id}")
                        } else {
                            format!("Deleted custom CLI harness: {id}")
                        };
                        self.push_orchestrator_toast(msg);
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to delete custom CLI '{id}': {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::UpsertApiEndpoint {
                id,
                name,
                base_url,
                api_key,
                enabled,
                allowed_models,
                default_model,
                role,
            } => {
                let current = orchestrator::snapshot();
                let is_update = id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|existing_id| {
                        current.api_endpoints.iter().any(|e| e.id == existing_id)
                    });
                let resolved_id = id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        let existing_ids: Vec<&str> = current
                            .api_endpoints
                            .iter()
                            .map(|e| e.id.as_str())
                            .collect();
                        slugify_id(&name, "api-endpoint", &existing_ids)
                    });
                let fetched_preview = {
                    let view = lock(&self.runtime);
                    let matches_target = if is_update {
                        view.orchestrator_fetched_models_for.as_deref()
                            == Some(resolved_id.as_str())
                    } else {
                        view.orchestrator_fetched_models_for.is_none()
                    };
                    if matches_target && !view.orchestrator_fetched_models.is_empty() {
                        Some(view.orchestrator_fetched_models.clone())
                    } else {
                        None
                    }
                };
                let consumed_preview = fetched_preview.is_some();
                let upsert = ApiEndpointUpsert {
                    id: resolved_id.clone(),
                    name,
                    base_url,
                    api_key,
                    enabled,
                    discovered_models: fetched_preview,
                    allowed_models,
                    default_model,
                    role,
                };
                match orchestrator::upsert_api_endpoint(upsert) {
                    Ok(_) => {
                        if consumed_preview {
                            let mut view = lock(&self.runtime);
                            view.orchestrator_fetched_models.clear();
                            view.orchestrator_fetched_models_for = None;
                        }
                        self.push_log("ORCH", format!("Saved API endpoint '{resolved_id}'"));
                        let msg = if self.is_ru() {
                            format!("API-эндпоинт сохранён: {resolved_id}")
                        } else {
                            format!("Saved API endpoint: {resolved_id}")
                        };
                        self.push_orchestrator_toast(msg);
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to save API endpoint '{resolved_id}': {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::DeleteApiEndpoint { id } => {
                match orchestrator::delete_api_endpoint(&id) {
                    Ok(_) => {
                        self.push_log("ORCH", format!("Deleted API endpoint '{id}'"));
                        let msg = if self.is_ru() {
                            format!("API-эндпоинт удалён: {id}")
                        } else {
                            format!("Deleted API endpoint: {id}")
                        };
                        self.push_orchestrator_toast(msg);
                    }
                    Err(err) => {
                        self.push_log(
                            "WARN",
                            format!("[ORCH] Failed to delete API endpoint '{id}': {err}"),
                        );
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::FetchEndpointModels {
                id,
                base_url,
                api_key,
            } => {
                {
                    let mut view = lock(&self.runtime);
                    view.orchestrator_fetching_models = true;
                }
                self.notify_changed();
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    let saved_id = id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let res = if let Some(ep_id) = saved_id.as_deref() {
                        if base_url.trim().is_empty() || api_key.is_none() {
                            orchestrator::fetch_endpoint_models(ep_id)
                        } else {
                            orchestrator::discovery::fetch_endpoint_models(
                                base_url.trim(),
                                api_key.as_deref(),
                            )
                        }
                    } else {
                        orchestrator::discovery::fetch_endpoint_models(
                            base_url.trim(),
                            api_key.as_deref(),
                        )
                    };
                    match res {
                        Ok(models) => {
                            let count = models.len();
                            {
                                let mut view = lock(&ctrl.runtime);
                                view.orchestrator_fetching_models = false;
                                view.orchestrator_fetched_models = models;
                                view.orchestrator_fetched_models_for = saved_id;
                            }
                            ctrl.push_log(
                                "ORCH",
                                format!("Fetched {count} model(s) from endpoint"),
                            );
                            let msg = if ctrl.is_ru() {
                                format!("Получено моделей: {count}")
                            } else {
                                format!("Fetched {count} model(s)")
                            };
                            ctrl.push_orchestrator_toast(msg);
                        }
                        Err(err) => {
                            {
                                let mut view = lock(&ctrl.runtime);
                                view.orchestrator_fetching_models = false;
                            }
                            ctrl.push_log(
                                "WARN",
                                format!("[ORCH] Failed to fetch endpoint models: {err}"),
                            );
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::TestApiEndpoint { id } => {
                {
                    let mut view = lock(&self.runtime);
                    view.orchestrator_testing_endpoint = Some(id.clone());
                }
                self.notify_changed();
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    let res = orchestrator::test_api_endpoint(&id);
                    {
                        let mut view = lock(&ctrl.runtime);
                        if view.orchestrator_testing_endpoint.as_deref() == Some(id.as_str()) {
                            view.orchestrator_testing_endpoint = None;
                        }
                    }
                    match res {
                        Ok((latency_ms, count)) => {
                            ctrl.push_log(
                                "ORCH",
                                format!("API endpoint '{id}' OK ({latency_ms}ms, {count} models)"),
                            );
                            let msg = if ctrl.is_ru() {
                                format!("{id}: OK ({latency_ms} мс, моделей: {count})")
                            } else {
                                format!("{id}: OK ({latency_ms}ms, {count} models)")
                            };
                            ctrl.push_orchestrator_toast(msg);
                        }
                        Err(err) => {
                            ctrl.push_log(
                                "WARN",
                                format!("[ORCH] API endpoint '{id}' test failed: {err}"),
                            );
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::CancelSubagent { run_id } => {
                match orchestrator::cancel_run(&run_id) {
                    Ok(_) => {
                        self.push_log("ORCH", format!("Cancellation requested for {run_id}"));
                        let msg = if self.is_ru() {
                            format!("Отмена задачи: {run_id}")
                        } else {
                            format!("Cancelled subagent: {run_id}")
                        };
                        self.push_orchestrator_toast(msg);
                    }
                    Err(err) => {
                        self.push_log("WARN", format!("[ORCH] Failed to cancel {run_id}: {err}"));
                        self.push_orchestrator_toast(err);
                    }
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::ClearFinishedSubagents => {
                let cleared = orchestrator::clear_finished_runs();
                self.push_log(
                    "ORCH",
                    format!("Cleared {cleared} finished subagent run(s)"),
                );
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::SetExpandedRuns { run_ids } => {
                {
                    let mut view = lock(&self.runtime);
                    view.expanded_run_ids = run_ids.into_iter().collect();
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::OrchestratorReloadManifests => {
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    match orchestrator::reload_manifests() {
                        Ok(_report) => {
                            ctrl.push_log("ORCH", "Reloaded orchestrator manifests");
                            let msg = if ctrl.is_ru() {
                                "Манифесты оркестратора перезагружены".to_string()
                            } else {
                                "Orchestrator manifests reloaded".to_string()
                            };
                            ctrl.push_orchestrator_toast(msg);
                        }
                        Err(err) => {
                            ctrl.push_log(
                                "WARN",
                                format!("[ORCH] Failed to reload manifests: {err}"),
                            );
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::OrchestratorMarkRunsSeen { run_ids } => {
                let _marked = orchestrator::mark_runs_seen(&run_ids);
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::OrchestratorWorktreeCleanup {
                job_id,
                prune_orphans,
            } => {
                let workspace = PathBuf::from(&lock(&self.config).workspace);
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    let repo_root = if workspace.as_os_str().is_empty() {
                        None
                    } else {
                        Some(workspace)
                    };
                    match orchestrator::worktree_cleanup(
                        job_id.as_deref(),
                        repo_root.as_deref(),
                        prune_orphans,
                    ) {
                        Ok(_res) => {
                            {
                                let mut view = lock(&ctrl.runtime);
                                let should_clear_preview = match (&view.last_worktree_diff, &job_id)
                                {
                                    (Some(preview), Some(target)) => preview.job_id == *target,
                                    (Some(_), None) => true,
                                    (None, _) => false,
                                };
                                if should_clear_preview {
                                    view.last_worktree_diff = None;
                                }
                            }
                            let label = job_id.as_deref().unwrap_or("all");
                            ctrl.push_log(
                                "ORCH",
                                format!(
                                    "Worktree cleanup complete ({label}, prune_orphans={prune_orphans})"
                                ),
                            );
                            let msg = if ctrl.is_ru() {
                                "Очистка worktree завершена".to_string()
                            } else {
                                "Worktree cleanup complete".to_string()
                            };
                            ctrl.push_orchestrator_toast(msg);
                        }
                        Err(err) => {
                            ctrl.push_log("WARN", format!("[ORCH] Worktree cleanup failed: {err}"));
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::OrchestratorWorktreeDiff { job_id } => {
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    match orchestrator::worktree_diff(&job_id, 32_000) {
                        Ok(val) => {
                            let resolved_job_id = val
                                .get("job_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or(&job_id)
                                .to_string();
                            let branch = val
                                .get("branch")
                                .and_then(|v| v.as_str())
                                .map(str::to_string);
                            let diff = val
                                .get("diff")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            lock(&ctrl.runtime).last_worktree_diff = Some(WorktreeDiffPreview {
                                job_id: resolved_job_id,
                                branch,
                                diff,
                            });
                        }
                        Err(err) => {
                            ctrl.push_log(
                                "WARN",
                                format!("[ORCH] Worktree diff failed for {job_id}: {err}"),
                            );
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::OrchestratorClearWorktreeDiff => {
                lock(&self.runtime).last_worktree_diff = None;
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::StartUpdate => {
                let policy = {
                    let cfg = lock(&self.config);
                    NodePolicy {
                        workspace: PathBuf::from(&cfg.workspace),
                        read_only: cfg.read_only,
                        server_name: cfg.server_name.clone(),
                        ..NodePolicy::default()
                    }
                };
                if let Err(err) = rhm_core::updater::start_update_download(&policy) {
                    self.push_log("ERROR", format!("Update download failed: {err}"));
                    self.push_orchestrator_toast(err);
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::RestartToUpdate => {
                if let Err(err) = rhm_core::updater::trigger_restart_to_update() {
                    self.push_log("ERROR", format!("Restart to update failed: {err}"));
                    self.push_orchestrator_toast(err);
                }
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::CheckUpdate => {
                let _ = rhm_core::updater::trigger_update_check();
                self.notify_changed();
                CommandOutcome::Handled
            }
            UiCommand::GuiAgentAction { payload } => {
                let op = payload
                    .get("op")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status")
                    .to_string();
                let ctrl = Arc::clone(self);
                std::thread::spawn(move || {
                    let gui_rev_before = rhm_core::gui_agent::state_revision();
                    match rhm_core::gui_agent::handle_control_action(&payload) {
                        Ok(res) => {
                            let gui_rev_changed =
                                rhm_core::gui_agent::state_revision() != gui_rev_before;
                            if !matches!(op.as_str(), "status" | "test_api") || gui_rev_changed {
                                if let Some(handle) = lock(&ctrl.handle).as_ref() {
                                    handle.notify_tools_list_changed();
                                }
                            }
                            let live_fallback = res
                                .pointer("/snapshot/live_health/fallback_active")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let live_err_code = res
                                .pointer("/snapshot/live_health/last_error_code")
                                .and_then(|v| v.as_str())
                                .unwrap_or("LIVE_CONNECT_ERROR");
                            ctrl.push_log("GUI", format!("GUI Agent action '{op}' succeeded"));
                            if op == "test_api" {
                                let proto = res
                                    .get("protocol")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("api");
                                let ms =
                                    res.get("elapsed_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                                ctrl.push_orchestrator_toast(format!(
                                    "GUI Agent API OK ({proto}, {ms}ms)"
                                ));
                            } else if live_fallback
                                && matches!(
                                    op.as_str(),
                                    "configure_api" | "set_enabled" | "set_backend"
                                )
                            {
                                ctrl.push_log(
                                    "WARN",
                                    format!(
                                        "[GUI] Live model unavailable ({live_err_code}) — switched to standard gui_agent"
                                    ),
                                );
                                ctrl.push_orchestrator_toast(format!(
                                    "Live model unavailable ({live_err_code}) — switched to standard gui_agent"
                                ));
                            } else if op == "configure_api" {
                                ctrl.push_orchestrator_toast("GUI Agent API saved & activated");
                            } else if op == "set_backend" {
                                ctrl.push_orchestrator_toast("GUI Agent mode updated");
                            } else if op == "update_settings" {
                                ctrl.push_orchestrator_toast("GUI Agent settings saved");
                            }
                        }
                        Err(err) => {
                            if rhm_core::gui_agent::state_revision() != gui_rev_before {
                                if let Some(handle) = lock(&ctrl.handle).as_ref() {
                                    handle.notify_tools_list_changed();
                                }
                            }
                            ctrl.push_log("WARN", format!("[GUI] action '{op}' failed: {err}"));
                            ctrl.push_orchestrator_toast(err);
                        }
                    }
                    ctrl.notify_changed();
                });
                CommandOutcome::Handled
            }
            UiCommand::QuitApp => CommandOutcome::QuitApp,
        }
    }

    /// Build a complete serializable UI state snapshot.
    pub fn snapshot(&self) -> DesktopStateSnapshot {
        let cfg = lock(&self.config).clone();
        let mut view = lock(&self.runtime);
        let logs: Vec<LogEntry> = lock(&self.logs).iter().cloned().collect();
        let orchestrator_snap = orchestrator::snapshot();
        // Poll lightweight run summaries instead of cloning every full run
        // prompt and unbounded action history on each UI tick. The bounded
        // action tail keeps the monitor's "● RUN" / recent-tool rows live.
        let mut raw_runs = orchestrator::list_run_summaries(64, DESKTOP_RUN_ACTIONS_TAIL);
        raw_runs.sort_by_key(|a| std::cmp::Reverse(a.started_at_unix_ms));
        const MAX_RUN_OUTPUT_CHARS: usize = 64_000;
        let default_policy = NodePolicy::default();
        let orchestrator_runs: Vec<DesktopSubagentRun> = raw_runs
            .into_iter()
            .map(|run| {
                let (full_output, actions) = if view.expanded_run_ids.contains(&run.run_id) {
                    let out = orchestrator::global_runtime()
                        .handle_jobs(
                            &default_policy,
                            &serde_json::json!({
                                "action": "output",
                                "run_id": run.run_id,
                                "cursor": 0,
                                "max_chars": MAX_RUN_OUTPUT_CHARS,
                            }),
                        )
                        .ok()
                        .and_then(|val| {
                            val.get("output")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| run.output_preview.clone());
                    let acts = orchestrator::read_run_actions(&run.run_id);
                    (out, acts)
                } else {
                    (String::new(), Vec::new())
                };
                desktop_run_card_from_summary(run, full_output, actions)
            })
            .collect();

        let effective_port = view.bound_port.unwrap_or(cfg.port);
        let local_url = format!("http://127.0.0.1:{effective_port}");
        let base_origin = view.public_url.clone().unwrap_or_else(|| local_url.clone());
        let effective_no_auth = cfg.no_auth && cfg.tunnel_mode == TunnelMode::Cloudflare;
        let token = if effective_no_auth {
            None
        } else {
            view.active_token.clone().or_else(|| cfg.token.clone())
        };

        let mcp_base_url = format!("{}/mcp", base_origin.trim_end_matches('/'));
        let mcp_endpoint = build_mcp_endpoint_url(&base_origin, token.as_deref());
        let client_config_json =
            build_client_config_json(&cfg.server_name, &mcp_base_url, token.as_deref());
        let qr_url_svg = match &view.qr_url_cache {
            Some((cached_input, cached_svg)) if cached_input == &mcp_endpoint => cached_svg.clone(),
            _ => {
                let svg = render_qr_svg(&mcp_endpoint).unwrap_or_default();
                view.qr_url_cache = Some((mcp_endpoint.clone(), svg.clone()));
                svg
            }
        };
        let qr_json_svg = match &view.qr_json_cache {
            Some((cached_input, cached_svg)) if cached_input == &client_config_json => {
                cached_svg.clone()
            }
            _ => {
                let svg = render_qr_svg(&client_config_json).unwrap_or_default();
                view.qr_json_cache = Some((client_config_json.clone(), svg.clone()));
                svg
            }
        };

        let is_active = matches!(view.status, NodeStatus::Online | NodeStatus::Paused);
        let credentials_ready = match cfg.tunnel_mode {
            TunnelMode::Localhost => is_active,
            TunnelMode::OpenTunnel | TunnelMode::TailscaleFunnel | TunnelMode::Cloudflare => {
                view.tunnel_verified && is_active
            }
        };

        DesktopStateSnapshot {
            status: view.status,
            status_label: view.status.label().to_string(),
            node_name: cfg.server_name,
            port: effective_port,
            usage_today: view.usage_today,
            tunnel_mode: cfg.tunnel_mode,
            tunnel_verified: view.tunnel_verified,
            onboarding_completed: cfg.onboarding_completed,
            credentials_ready,
            public_url: view.public_url.clone(),
            local_url,
            mcp_base_url,
            mcp_endpoint,
            tailscale_state: view.tailscale_state.clone(),
            tailscale_auth_url: view.tailscale_auth_url.clone(),
            cloudflare_edge: view.cloudflare_edge.clone(),
            opentunnel_state: view.opentunnel_state.clone(),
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
            theme: cfg.theme.clone(),
            logs,
            orchestrator: orchestrator_snap,
            orchestrator_scanning: view.orchestrator_scanning,
            orchestrator_fetching_models: view.orchestrator_fetching_models,
            orchestrator_testing_endpoint: view.orchestrator_testing_endpoint.clone(),
            orchestrator_fetched_models: view.orchestrator_fetched_models.clone(),
            orchestrator_runs,
            orchestrator_toast: view.orchestrator_toast.clone(),
            orchestrator_toast_seq: view.orchestrator_toast_seq,
            last_worktree_diff: view.last_worktree_diff.clone(),
            tools_hub: {
                let (running, errs) = lock(&self.handle)
                    .as_ref()
                    .map(|h| h.tools_hub_runtime())
                    .unwrap_or_default();
                rhm_core::tools_hub::build_snapshot(
                    &rhm_core::tools_hub::load_config(),
                    Some(&base_origin),
                    &running,
                    &errs,
                )
            },
            update: rhm_core::updater::live_update_snapshot(),
            gui_agent: rhm_core::gui_agent::ui_payload(),
            hid_driver: rhm_core::hid_input::current_hid_status(),
            hid_backend: cfg.hid_backend,
            allow_elevated_input: cfg.allow_elevated_input,
            hid_elevated_audit_count: rhm_core::hid_input::recent_elevated_audit_entries(200).len(),
            tailscale_plugin: rhm_node::tailscale_plugin::plugin_status_snapshot(),
        }
    }
}

/// Build a desktop run card from a lightweight polled [`SubagentRunSummary`].
///
/// The summary already carries everything the monitor renders for every card
/// (status/agent state, elapsed time, output preview, worktree metadata and the
/// bounded `actions_tail`). `full_output` and the complete `actions` history are
/// attached only when the user has expanded that run, via the existing
/// full-output/action IPC paths.
fn desktop_run_card_from_summary(
    run: SubagentRunSummary,
    full_output: String,
    actions: Vec<RunAction>,
) -> DesktopSubagentRun {
    DesktopSubagentRun {
        run,
        full_output,
        actions,
    }
}

fn human_tool_label(tool: &str) -> &str {
    match tool {
        "read_file" => "Read file",
        "write_file" => "Write file",
        "edit_file" => "Edit file",
        "batch_read" => "Batch read",
        "batch_edit" => "Batch edit",
        "list_dir" => "List dir",
        "glob_find" => "Find files",
        "grep_search" => "Search code",
        "bash_exec" => "Run shell",
        "run_job" => "Start job",
        "job_output" => "Job output",
        "job_list" => "List jobs",
        "job_kill" => "Kill job",
        "git_status" => "Git status",
        "git_diff" => "Git diff",
        "orchestrator_status" => "Orchestrator status",
        "orchestrator_dispatch" => "Dispatch subagents",
        "orchestrator_jobs" => "Subagent jobs",
        "orchestrator_config" => "Orchestrator config",
        "orchestrator_lease" => "Write leases",
        "system_info" => "System info",
        "system_vitals" => "System vitals",
        "device_info" => "Device info",
        "mesh_status" => "Mesh status",
        "node_control" => "Node control",
        "screen_capture" => "Screen capture",
        "desktop_input" => "Desktop input",
        "read_media" => "Read media",
        "share_file" => "Share file",
        "serve_dir" => "Serve dir",
        "share_gdrive" => "Share to Drive",
        "win_places" => "Windows places",
        "fs_index" => "File index",
        other => other,
    }
}

fn slugify_id(raw: &str, fallback: &str, existing: &[&str]) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !base.is_empty() {
            base.push('-');
            prev_dash = true;
        }
    }
    let base = base.trim_matches('-');
    let root = if base.is_empty() { fallback } else { base };
    if !existing.contains(&root) {
        return root.to_string();
    }
    for n in 2..1000 {
        let candidate = format!("{root}-{n}");
        if !existing.iter().any(|&e| e == candidate) {
            return candidate;
        }
    }
    format!("{root}-{}", uuid::Uuid::new_v4().simple())
}

fn has_active_runs_in_summary(summary: &serde_json::Value) -> bool {
    summary
        .get("active_runs")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|count| count > 0)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(windows)]
fn format_wall_clock() -> String {
    #[repr(C)]
    struct SystemTimeWin {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    let mut st = std::mem::MaybeUninit::<SystemTimeWin>::zeroed();
    // SAFETY: `GetLocalTime` populates the entire `SYSTEMTIME` struct.
    let st = unsafe {
        GetLocalTime(st.as_mut_ptr());
        st.assume_init()
    };
    format!("{:02}:{:02}:{:02}", st.w_hour, st.w_minute, st.w_second)
}

#[cfg(all(unix, target_pointer_width = "64"))]
fn format_wall_clock() -> String {
    extern "C" {
        fn time(tloc: *mut i64) -> i64;
        fn localtime_r(timep: *const i64, result: *mut u8) -> *mut u8;
        fn strftime(s: *mut u8, max: usize, format: *const u8, tm: *const u8) -> usize;
    }

    let now = unsafe { time(std::ptr::null_mut()) };
    let mut tm_buf = [0_u64; 16];
    let tm_ptr = unsafe { localtime_r(&now, tm_buf.as_mut_ptr().cast::<u8>()) };
    if !tm_ptr.is_null() {
        let mut out = [0_u8; 16];
        let fmt = b"%H:%M:%S\0";
        let len = unsafe { strftime(out.as_mut_ptr(), out.len(), fmt.as_ptr(), tm_ptr) };
        if len == 8 {
            if let Ok(s) = std::str::from_utf8(&out[..len]) {
                return s.to_string();
            }
        }
    }
    format_wall_clock_utc()
}

#[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
fn format_wall_clock() -> String {
    format_wall_clock_utc()
}

#[cfg(not(windows))]
fn format_wall_clock_utc() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Install or start the privileged `RhmInputBroker` service (and stage `rhm-vhid.inf`
/// if present alongside the binary) via an elevated Windows UAC PowerShell prompt.
#[cfg(windows)]
fn install_or_start_hid_driver_elevated() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // 0. Fast-path: if the broker is already running and healthy, no UAC prompt is needed.
    let pipe_name = rhm_core::hid_input::active_hid_config().resolved_pipe_name();
    let transport = rhm_core::hid_input::WinNamedPipeTransport::new(&pipe_name);
    {
        use rhm_core::hid_input::HidTransport;
        if let Ok(resp) = transport.send(&rhm_core::hid_input::HidBrokerCommand::Ping) {
            if resp.ok && resp.driver_ready {
                let mode = resp.mode.as_deref().unwrap_or("hid");
                return Ok(match mode {
                    "vhid" => "HID Kernel Driver & Broker are active".to_string(),
                    "elevated_sendinput" => {
                        "Elevated Admin Input Broker is active (UAC/Admin windows supported)"
                            .to_string()
                    }
                    _ => format!("HID Input Broker active ({mode})"),
                });
            }
        }
    }

    // 1. Locate `rhm-input-broker.exe` next to current exe or standard install directories.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("rhm-input-broker.exe"));
        }
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let local_root = PathBuf::from(&local_app);
        candidates.push(
            local_root
                .join("RemoteHarnessMCP")
                .join("rhm-input-broker.exe"),
        );
        candidates.push(
            local_root
                .join("Programs")
                .join("RemoteHarnessMCP")
                .join("rhm-input-broker.exe"),
        );
    }
    candidates
        .push(PathBuf::from(r"C:\Program Files\RemoteHarnessMCP").join("rhm-input-broker.exe"));

    let broker_exe = candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| {
            "rhm-input-broker.exe not found next to rhm-desktop.exe. Build it with `cargo build -p rhm-input-broker` or run the installer with HID Driver enabled.".to_string()
        })?;

    // Optional UMDF2 driver INF next to exe or in drivers/rhm-vhid/rhm-vhid.inf
    let mut inf_candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = broker_exe.parent() {
        inf_candidates.push(dir.join("rhm-vhid.inf"));
        inf_candidates.push(dir.join("drivers").join("rhm-vhid").join("rhm-vhid.inf"));
    }
    let inf_path = inf_candidates.into_iter().find(|p| p.is_file());

    let broker_str = broker_exe.to_string_lossy().replace('\'', "''");
    let mut ps_lines = vec![
        "$ErrorActionPreference = 'Continue'".to_string(),
        format!("$broker = '{broker_str}'"),
        "Get-Process -Name 'rhm-input-broker' -ErrorAction SilentlyContinue | Stop-Process -Force"
            .to_string(),
        "Start-Sleep -Milliseconds 150".to_string(),
    ];
    if let Some(inf) = inf_path {
        let inf_str = inf.to_string_lossy().replace('\'', "''");
        ps_lines.push(format!(
            "& pnputil.exe /add-driver '{inf_str}' /install | Out-Null"
        ));
    }
    // Launch the broker elevated in the user's interactive desktop session (Session 1) so
    // it can serve both `rhm-vhid` (when installed) and elevated Admin SendInput (UIPI bypass).
    ps_lines.push(
        "Start-Process -FilePath $broker -ArgumentList '--console' -WindowStyle Hidden".to_string(),
    );
    ps_lines.push(
        "Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue".to_string(),
    );

    let script_path =
        std::env::temp_dir().join(format!("rhm-hid-start-{}.ps1", std::process::id()));
    std::fs::write(&script_path, ps_lines.join("\r\n"))
        .map_err(|e| format!("failed to write temporary UAC script: {e}"))?;

    let script_escaped = script_path.to_string_lossy().replace('\'', "''");
    // Do NOT pass `-Wait` to `Start-Process -Verb RunAs`: `ShellExecuteEx` already blocks
    // until the user accepts or cancels the UAC prompt, whereas `-Wait` can hang indefinitely
    // on the long-lived `rhm-input-broker.exe --console` child process handles.
    let launch_cmd = format!(
        "try {{ Start-Process -FilePath 'powershell.exe' -Verb RunAs -WindowStyle Hidden -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File','{script_escaped}') -ErrorAction Stop; exit 0 }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
    );

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &launch_cmd,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    match output {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let _ = std::fs::remove_file(&script_path);
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                "UAC prompt was cancelled or denied".to_string()
            } else {
                stderr
            };
            return Err(detail);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&script_path);
            return Err(format!("failed to invoke UAC prompt: {e}"));
        }
    }

    // Probe \\.\pipe\rhm-input-broker directly (even if preference was OsApiOnly).
    for _ in 0..40 {
        use rhm_core::hid_input::HidTransport;
        if let Ok(resp) = transport.send(&rhm_core::hid_input::HidBrokerCommand::Ping) {
            if resp.ok {
                let mode = resp.mode.as_deref().unwrap_or("hid");
                return Ok(match mode {
                    "vhid" => "HID Kernel Driver & Broker are active".to_string(),
                    "elevated_sendinput" => {
                        "Elevated Admin Input Broker is active (UAC/Admin windows supported)"
                            .to_string()
                    }
                    _ => format!("HID Input Broker active ({mode})"),
                });
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    Err(
        "rhm-input-broker did not respond on \\\\.\\pipe\\rhm-input-broker after UAC start"
            .to_string(),
    )
}

#[cfg(not(windows))]
fn install_or_start_hid_driver_elevated() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        Err("On macOS, grant Accessibility & Input Monitoring permissions in System Settings -> Privacy & Security.".to_string())
    }
    #[cfg(target_os = "linux")]
    {
        Err("On Linux, ensure /dev/uinput is accessible (add your user to the `input` group and reload udev rules).".to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("HID broker auto-install is only supported on Windows.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_wall_clock_uses_local_timezone() {
        let ts = format_wall_clock();
        assert_eq!(ts.len(), 8, "expected HH:MM:SS, got {ts:?}");
        let parts: Vec<&str> = ts.split(':').collect();
        assert_eq!(parts.len(), 3, "expected 3 colon-separated parts: {ts:?}");
        let h: i64 = parts[0].parse().expect("valid hour");
        let m: i64 = parts[1].parse().expect("valid minute");
        let s: i64 = parts[2].parse().expect("valid second");
        assert!((0..24).contains(&h), "hour out of range: {h}");
        assert!((0..60).contains(&m), "minute out of range: {m}");
        assert!((0..60).contains(&s), "second out of range: {s}");

        let actual_secs = h * 3600 + m * 60 + s;
        let _ = actual_secs;

        #[cfg(windows)]
        {
            use std::time::{SystemTime, UNIX_EPOCH};

            #[repr(C)]
            struct SystemTimeWin {
                w_year: u16,
                w_month: u16,
                w_day_of_week: u16,
                w_day: u16,
                w_hour: u16,
                w_minute: u16,
                w_second: u16,
                w_milliseconds: u16,
            }

            #[repr(C)]
            struct TimeZoneInformation {
                bias: i32,
                standard_name: [u16; 32],
                standard_date: SystemTimeWin,
                standard_bias: i32,
                daylight_name: [u16; 32],
                daylight_date: SystemTimeWin,
                daylight_bias: i32,
            }

            #[link(name = "kernel32")]
            extern "system" {
                fn GetTimeZoneInformation(
                    lp_time_zone_information: *mut TimeZoneInformation,
                ) -> u32;
            }

            const TIME_ZONE_ID_STANDARD: u32 = 1;
            const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
            const TIME_ZONE_ID_INVALID: u32 = 0xFFFF_FFFF;

            let mut tzi = std::mem::MaybeUninit::<TimeZoneInformation>::zeroed();
            let id = unsafe { GetTimeZoneInformation(tzi.as_mut_ptr()) };
            assert_ne!(id, TIME_ZONE_ID_INVALID, "GetTimeZoneInformation failed");
            let tzi = unsafe { tzi.assume_init() };
            let effective_bias_mins = match id {
                TIME_ZONE_ID_STANDARD => tzi.bias + tzi.standard_bias,
                TIME_ZONE_ID_DAYLIGHT => tzi.bias + tzi.daylight_bias,
                _ => tzi.bias,
            };

            let utc_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after UNIX_EPOCH")
                .as_secs() as i64;
            // Win32 defines: UTC = local + bias, so local = UTC - bias.
            let expected_secs = (utc_secs - i64::from(effective_bias_mins) * 60).rem_euclid(86_400);
            let diff = (actual_secs - expected_secs).rem_euclid(86_400);
            let delta = diff.min(86_400 - diff);
            assert!(
                delta <= 2,
                "format_wall_clock() = {ts} ({actual_secs}s) did not match expected local time ({expected_secs}s, bias={effective_bias_mins}m)"
            );
        }

        #[cfg(all(unix, target_pointer_width = "64"))]
        {
            use std::time::{SystemTime, UNIX_EPOCH};

            extern "C" {
                fn time(tloc: *mut i64) -> i64;
                fn localtime_r(timep: *const i64, result: *mut u8) -> *mut u8;
                fn strftime(s: *mut u8, max: usize, format: *const u8, tm: *const u8) -> usize;
            }

            let now = unsafe { time(std::ptr::null_mut()) };
            let mut tm_buf = [0_u64; 16];
            let tm_ptr = unsafe { localtime_r(&now, tm_buf.as_mut_ptr().cast::<u8>()) };
            assert!(!tm_ptr.is_null(), "localtime_r failed");
            let mut out = [0_u8; 16];
            let fmt = b"%z\0";
            let len = unsafe { strftime(out.as_mut_ptr(), out.len(), fmt.as_ptr(), tm_ptr) };
            let tz = std::str::from_utf8(&out[..len]).expect("valid utf8 %z");
            if tz.len() == 5 {
                let sign: i64 = if tz.starts_with('-') { -1 } else { 1 };
                let tz_h: i64 = tz[1..3].parse().expect("tz hour");
                let tz_m: i64 = tz[3..5].parse().expect("tz min");
                let offset_secs = sign * (tz_h * 3600 + tz_m * 60);
                let utc_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("system clock after UNIX_EPOCH")
                    .as_secs() as i64;
                let expected_secs = (utc_secs + offset_secs).rem_euclid(86_400);
                let diff = (actual_secs - expected_secs).rem_euclid(86_400);
                let delta = diff.min(86_400 - diff);
                assert!(
                    delta <= 2,
                    "format_wall_clock() = {ts} ({actual_secs}s) did not match expected local time ({expected_secs}s, tz={tz})"
                );
            }
        }
    }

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
        assert_eq!(
            ctrl.handle_command(UiCommand::SetHidBackend {
                preference: rhm_core::hid_input::InputBackendPreference::OsApiOnly
            }),
            CommandOutcome::Handled
        );
        assert_eq!(
            ctrl.handle_command(UiCommand::SetAllowElevatedInput { enabled: true }),
            CommandOutcome::Handled
        );

        let snap = ctrl.snapshot();
        assert!(snap.read_only);
        assert_eq!(snap.isolation, IsolationMode::Strict);
        assert!(!snap.remote_control);
        assert_eq!(
            snap.hid_backend,
            rhm_core::hid_input::InputBackendPreference::OsApiOnly
        );
        assert!(snap.allow_elevated_input);
        assert_eq!(snap.hid_driver.active_backend, "os_api");
        assert!(snap.qr_url_svg.contains("<svg"));
        assert!(snap.qr_json_svg.contains("<svg"));

        let saved = DesktopConfig::load_from(&dir.join("config.json")).expect("saved config");
        assert!(saved.read_only);
        assert_eq!(saved.isolation, IsolationMode::Strict);
        assert!(!saved.remote_control);
        assert_eq!(
            saved.hid_backend,
            rhm_core::hid_input::InputBackendPreference::OsApiOnly
        );
        assert!(saved.allow_elevated_input);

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
        assert_eq!(decoded["credentials_ready"], false);
        assert_eq!(decoded["onboarding_completed"], false);
        assert!(decoded["mcp_endpoint"].as_str().unwrap().contains("/mcp"));
        assert!(decoded["orchestrator"].is_object());
        assert_eq!(decoded["orchestrator_scanning"], false);
        assert!(decoded["orchestrator_runs"].is_array());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slugify_id_normalizes_and_deduplicates() {
        assert_eq!(
            slugify_id("My Custom CLI!", "fallback", &[]),
            "my-custom-cli"
        );
        assert_eq!(
            slugify_id("Local Ollama", "api", &["local-ollama"]),
            "local-ollama-2"
        );
        assert_eq!(slugify_id("   ", "custom-cli", &[]), "custom-cli");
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
        assert!(!snap.credentials_ready);

        // NeedsHTTPS / NeedsFunnel auth URLs are surfaced while remaining Starting.
        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "NeedsHTTPS".to_string(),
        });
        ctrl.on_node_event(NodeEvent::TailscaleAuthUrl {
            url: "https://login.tailscale.com/admin/dns".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert!(!snap.credentials_ready);
        assert_eq!(snap.tailscale_state.as_deref(), Some("NeedsHTTPS"));
        assert_eq!(
            snap.tailscale_auth_url.as_deref(),
            Some("https://login.tailscale.com/admin/dns")
        );

        // TailscaleReady sets public_url & "Verifying", but stays Starting (yellow) and credentials hidden.
        ctrl.on_node_event(NodeEvent::TailscaleReady {
            url: "https://test-node.tail123.ts.net".to_string(),
            mcp_url: "https://test-node.tail123.ts.net/mcp".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert!(!snap.tunnel_verified);
        assert!(!snap.credentials_ready);
        assert_eq!(
            snap.public_url.as_deref(),
            Some("https://test-node.tail123.ts.net")
        );
        assert_eq!(snap.tailscale_state.as_deref(), Some("Verifying"));
        assert!(snap.tailscale_auth_url.is_none());

        // TailscaleState("Verified") flips tunnel_verified = true, status = Online, credentials_ready = true.
        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "Verified".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Online);
        assert!(snap.tunnel_verified);
        assert!(snap.credentials_ready);
        assert_eq!(snap.tailscale_state.as_deref(), Some("Verified"));
        assert!(snap.tailscale_auth_url.is_none());

        // TailscaleError moves status to Error, clears auth URL, and hides credentials.
        ctrl.on_node_event(NodeEvent::TailscaleAuthUrl {
            url: "https://login.tailscale.com/f/funnel".to_string(),
        });
        ctrl.on_node_event(NodeEvent::TailscaleError {
            message: "funnel timeout".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Error);
        assert!(!snap.tunnel_verified);
        assert!(!snap.credentials_ready);
        assert!(snap.tailscale_auth_url.is_none());
        assert_eq!(snap.last_error.as_deref(), Some("funnel timeout"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailscale_error_recovers_after_ready_and_verified() {
        let (ctrl, dir) = test_controller("ts-error-recovery");
        assert_eq!(
            ctrl.handle_command(UiCommand::SetTunnelMode {
                mode: TunnelMode::TailscaleFunnel,
            }),
            CommandOutcome::Handled
        );

        ctrl.on_node_event(NodeEvent::TailscaleError {
            message: "funnel timeout".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Error);
        assert_eq!(snap.last_error.as_deref(), Some("funnel timeout"));

        ctrl.on_node_event(NodeEvent::TailscaleReady {
            url: "https://test-node.tail123.ts.net".to_string(),
            mcp_url: "https://test-node.tail123.ts.net/mcp".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Starting);
        assert!(snap.last_error.is_none());

        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "Verified".to_string(),
        });
        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Online);
        assert!(snap.tunnel_verified);
        assert!(snap.last_error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailscale_unverified_marks_online_and_credentials_ready_with_warning() {
        let (ctrl, dir) = test_controller("ts-unverified");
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

        ctrl.on_node_event(NodeEvent::TailscaleReady {
            url: "https://test-node.tail123.ts.net".to_string(),
            mcp_url: "https://test-node.tail123.ts.net/mcp".to_string(),
        });
        ctrl.on_node_event(NodeEvent::TailscaleState {
            state: "Unverified".to_string(),
        });

        let snap = ctrl.snapshot();
        assert_eq!(snap.status, NodeStatus::Online);
        assert!(snap.tunnel_verified);
        assert!(snap.credentials_ready);
        assert_eq!(snap.tailscale_state.as_deref(), Some("Unverified"));
        assert!(snap.last_error.is_none());
        assert!(
            snap.logs
                .iter()
                .any(|entry| entry.level == "WARN" && entry.message.contains("Unverified")),
            "expected non-fatal WARN log entry for Unverified state"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_auth_with_tailscale_funnel_still_ensures_token() {
        let dir =
            std::env::temp_dir().join(format!("rhm-desktop-ctrl-{}-noauth-ts", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let cfg = DesktopConfig {
            server_name: "test-node".to_string(),
            port: 0,
            tunnel_mode: TunnelMode::TailscaleFunnel,
            no_auth: true,
            workspace: dir.to_string_lossy().into_owned(),
            auto_start: false,
            token: None,
            ..DesktopConfig::default()
        };

        let ctrl = NodeController::new(cfg, path).expect("create controller");
        let token = lock(&ctrl.config).token.clone();
        assert!(
            token.as_deref().is_some_and(|t| !t.trim().is_empty()),
            "TailscaleFunnel with no_auth=true must still ensure a bearer token"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_from_node_detects_revision_change_and_active_run_summary() {
        assert!(!has_active_runs_in_summary(&serde_json::json!({})));
        assert!(!has_active_runs_in_summary(&serde_json::json!({
            "active_runs": 0,
            "total_runs": 4
        })));
        assert!(has_active_runs_in_summary(&serde_json::json!({
            "active_runs": 1,
            "total_runs": 4
        })));

        let (ctrl, dir) = test_controller("sync-rev");
        // Initial revision matches orchestrator::state_revision(), and no runs are active.
        assert!(!ctrl.sync_from_node());

        // Simulate an external orchestrator state bump.
        lock(&ctrl.runtime).last_orch_revision = 0;
        assert!(ctrl.sync_from_node());
        assert!(!ctrl.sync_from_node());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_run_summary() -> SubagentRunSummary {
        use rhm_core::orchestrator::config::AgentRole;
        use rhm_core::orchestrator::runs::{AgentState, RunActionSummary, RunStatus};

        SubagentRunSummary {
            run_id: "run-summary-1".to_string(),
            batch_id: Some("batch-1".to_string()),
            target_id: "harness-a".to_string(),
            target_kind: "cli".to_string(),
            model: Some("model-x".to_string()),
            role: AgentRole::Coding,
            prompt_summary: "summarized prompt".to_string(),
            status: RunStatus::Running,
            agent_state: AgentState::Working,
            blocked_reason: None,
            seen: true,
            worktree_path: Some("C:\\tmp\\wt".to_string()),
            worktree_branch: Some("rhm/run-1".to_string()),
            diff_stat: Some("1 file changed".to_string()),
            changed_files: vec!["src/lib.rs".to_string()],
            missing_expected_files: Vec::new(),
            verdict: None,
            failure_summary: None,
            actions_stats: None,
            stderr_tail: None,
            safe_to_retry: false,
            started_at_unix_ms: 1_700_000_000_000,
            elapsed_ms: 42_000,
            exit_code: None,
            turns_used: 3,
            output_preview: "preview text".to_string(),
            output_chars: 1_234,
            truncated: false,
            error: None,
            actions_total: 30,
            actions_tail: vec![RunActionSummary {
                key: "action-29".to_string(),
                timestamp: "12:00:29".to_string(),
                level: "RUN".to_string(),
                tool_name: "grep_search".to_string(),
                tool_label: "Search code".to_string(),
                args_summary: "pattern=foo".to_string(),
                result_summary: "2 matches".to_string(),
                duration_ms: Some(17),
                running: true,
            }],
        }
    }

    #[test]
    fn desktop_polling_maps_run_summaries_to_cards_without_full_prompts() {
        let card = desktop_run_card_from_summary(sample_run_summary(), String::new(), Vec::new());
        let json = serde_json::to_value(&card).expect("serialize desktop run card");

        // Every field the monitor renders from a polled card is preserved.
        assert_eq!(json["run_id"], "run-summary-1");
        assert_eq!(json["batch_id"], "batch-1");
        assert_eq!(json["target_id"], "harness-a");
        assert_eq!(json["target_kind"], "cli");
        assert_eq!(json["model"], "model-x");
        assert_eq!(json["role"], "coding");
        assert_eq!(json["prompt_summary"], "summarized prompt");
        assert_eq!(json["status"], "running");
        assert_eq!(json["agent_state"], "working");
        assert_eq!(json["seen"], true);
        assert_eq!(json["worktree_path"], "C:\\tmp\\wt");
        assert_eq!(json["worktree_branch"], "rhm/run-1");
        assert_eq!(json["diff_stat"], "1 file changed");
        assert_eq!(json["changed_files"], serde_json::json!(["src/lib.rs"]));
        assert_eq!(json["started_at_unix_ms"], 1_700_000_000_000_u64);
        assert_eq!(json["elapsed_ms"], 42_000);
        assert_eq!(json["turns_used"], 3);
        assert_eq!(json["output_preview"], "preview text");
        assert_eq!(json["output_chars"], 1_234);
        assert_eq!(json["truncated"], false);
        assert_eq!(json["actions_total"], 30);

        // The bounded action tail drives the live "● RUN" row without the
        // unbounded full action payloads.
        let tail = json["actions_tail"].as_array().expect("actions_tail array");
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0]["tool_name"], "grep_search");
        assert_eq!(tail[0]["args_summary"], "pattern=foo");
        assert_eq!(tail[0]["result_summary"], "2 matches");
        assert_eq!(tail[0]["duration_ms"], 17);
        assert_eq!(tail[0]["running"], true);
        assert!(tail[0].get("args_full").is_none());
        assert!(tail[0].get("result_full").is_none());

        // Polling summaries must never leak the full prompt or a full action
        // history for collapsed cards.
        assert!(json.get("prompt").is_none());
        assert!(json.get("actions").is_none());
        assert!(!json.to_string().contains("args_full"));
        assert!(!json.to_string().contains("result_full"));
    }

    #[test]
    fn desktop_run_cards_keep_lazily_fetched_detail_for_expanded_runs() {
        use rhm_core::orchestrator::runs::{AgentState, RunAction, RunStatus};

        let mut summary = sample_run_summary();
        summary.status = RunStatus::Succeeded;
        summary.agent_state = AgentState::Done;
        let card = desktop_run_card_from_summary(
            summary,
            "line one\nline two".to_string(),
            vec![RunAction {
                key: "action-29".to_string(),
                timestamp: "12:00:29".to_string(),
                level: "TOOL".to_string(),
                tool_name: "grep_search".to_string(),
                tool_label: "Search code".to_string(),
                args_summary: "pattern=foo".to_string(),
                args_full: "{\"pattern\":\"foo\"}".to_string(),
                result_summary: "2 matches".to_string(),
                result_full: "src/lib.rs:1\nsrc/main.rs:2".to_string(),
                duration_ms: Some(17),
                running: false,
            }],
        );
        let json = serde_json::to_value(&card).expect("serialize expanded desktop run card");

        assert_eq!(json["status"], "succeeded");
        assert_eq!(json["agent_state"], "done");
        assert_eq!(json["elapsed_ms"], 42_000);
        assert_eq!(json["output_preview"], "preview text");
        assert_eq!(json["full_output"], "line one\nline two");

        // Expanded cards keep the full action history (selection is unchanged);
        // the bounded summary tail remains available alongside it.
        let actions = json["actions"].as_array().expect("full actions array");
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["args_full"], "{\"pattern\":\"foo\"}");
        assert_eq!(actions[0]["result_full"], "src/lib.rs:1\nsrc/main.rs:2");
        assert_eq!(json["actions_total"], 30);
        assert_eq!(json["actions_tail"][0]["tool_name"], "grep_search");
    }

    #[test]
    fn gui_pick_storage_dir_returns_picker_outcome() {
        let (ctrl, dir) = test_controller("gui-pick-storage");
        assert_eq!(
            ctrl.handle_command(UiCommand::GuiPickStorageDir),
            CommandOutcome::PickGuiStorageDir
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
