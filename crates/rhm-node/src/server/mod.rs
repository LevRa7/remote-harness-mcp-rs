//! Reusable MCP server engine shared by the CLI binary and native bindings.
//!
//! The public surface is [`NodeConfig`], [`NodeEvent`], [`EventCallback`],
//! [`NodeHandle`] and [`start_node`]. Everything else in this module is an
//! implementation detail of the HTTP/SSE transport.

mod auth;
mod compression;
mod local_control;
mod mcp;
mod mcp_proxy;
mod runtime_info;
mod sse;
#[cfg(test)]
mod tests;
mod web;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::{header, HeaderMap};
use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use rhm_core::node_tools;
use rhm_core::policy::NodePolicy;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auth_2fa::{AuthRateLimiter, PasswordStore, WebSessionStore};
use sse::{broadcast_tools_list_changed, run_session_reaper, SessionEntry, StreamableSseBuffer};

pub(super) const MCP_SESSION_HEADER: &str = "mcp-session-id";
pub(super) const PROTOCOL_VERSION: &str = "2024-11-05";
pub(super) const MAX_RECENT_LOGS: usize = 60;
pub(super) const WEB_SESSION_COOKIE_NAME: &str = "rhm_web_session";
pub(super) const WEB_SESSION_MAX_AGE_SECS: u64 = 12 * 3600;

/// Configuration for one embedded MCP server instance.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub host: String,
    pub port: u16,
    pub workspace: Option<PathBuf>,
    pub read_only: bool,
    pub write_roots: Vec<PathBuf>,
    pub no_shell: bool,
    pub token: Option<String>,
    pub no_auth: bool,
    pub server_name: Option<String>,
    pub funnel: bool,
    pub cloudflare: bool,
    pub opentunnel: bool,
    pub token_file: PathBuf,
    pub state_dir: Option<PathBuf>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 18096,
            workspace: None,
            read_only: false,
            write_roots: Vec::new(),
            no_shell: false,
            token: None,
            no_auth: false,
            server_name: None,
            funnel: false,
            cloudflare: false,
            opentunnel: false,
            token_file: PathBuf::from("./.mcp_token"),
            state_dir: None,
        }
    }
}

/// Lifecycle notifications emitted by [`start_node`].
#[derive(Debug, Clone)]
pub enum NodeEvent {
    Listening {
        addr: SocketAddr,
        server_name: String,
        auth_mode: String,
        bearer_token: Option<String>,
    },
    CloudflareReady {
        url: String,
        mcp_url: String,
        edge: String,
    },
    OpenTunnelStarting,
    OpenTunnelState {
        state: String,
    },
    OpenTunnelReady {
        url: String,
        mcp_url: String,
    },
    OpenTunnelError {
        message: String,
    },
    TailscaleStarting {
        hostname: String,
        port: u16,
    },
    TailscaleState {
        state: String,
    },
    TailscaleAuthUrl {
        url: String,
    },
    TailscaleReady {
        url: String,
        mcp_url: String,
    },
    TailscaleError {
        message: String,
    },
    ToolCallStarted {
        call_id: u64,
        tool: String,
        args_summary: String,
        args_full: String,
    },
    ToolCall {
        call_id: u64,
        tool: String,
        args_summary: String,
        args_full: String,
        result_summary: String,
        result_full: String,
        ok: bool,
        elapsed_ms: u64,
    },
    Stopped,
}

static TOOL_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_tool_call_id() -> u64 {
    TOOL_CALL_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Callback invoked for every [`NodeEvent`].
pub type EventCallback = Arc<dyn Fn(NodeEvent) + Send + Sync>;

pub(super) fn emit_event(callback: Option<&EventCallback>, event: NodeEvent) {
    if let Some(callback) = callback {
        callback(event);
    }
}

/// A running embedded MCP server.
pub struct NodeHandle {
    local_addr: SocketAddr,
    requested_port: u16,
    server_name: String,
    auth_mode: String,
    bearer_token: Option<String>,
    cloudflare_url: Option<String>,
    policy: Arc<Mutex<NodePolicy>>,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    tool_calls: Arc<AtomicU64>,
    landing_lang: Arc<Mutex<String>>,
    mcp_proxy: Arc<mcp_proxy::McpProxyManager>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<anyhow::Result<()>>,
}

impl NodeHandle {
    /// Runtime status of managed local MCP proxy servers (`running` slugs and error map).
    pub fn tools_hub_runtime(
        &self,
    ) -> (
        std::collections::BTreeSet<String>,
        std::collections::BTreeMap<String, String>,
    ) {
        (
            self.mcp_proxy.running_slugs(),
            self.mcp_proxy.errors_snapshot(),
        )
    }

    /// Stop a running stdio MCP proxy child (e.g. after edit, disable, or delete).
    pub async fn stop_mcp_proxy(&self, slug: &str) {
        self.mcp_proxy.stop_server(slug).await;
    }

    /// Stop all running stdio MCP proxy children.
    pub async fn stop_all_mcp_proxies(&self) {
        self.mcp_proxy.stop_all().await;
    }

    /// The address the listener is actually bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The port originally requested in [`NodeConfig::port`].
    pub fn requested_port(&self) -> u16 {
        self.requested_port
    }

    /// Whether the bound port differs from a non-zero requested port (e.g.
    /// after an `AddrInUse` fallback).
    pub fn port_drifted(&self) -> bool {
        self.requested_port != 0 && self.local_addr.port() != self.requested_port
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn auth_mode(&self) -> &str {
        &self.auth_mode
    }

    /// The effective bearer token, if authentication is enabled.
    pub fn bearer_token(&self) -> Option<&str> {
        self.bearer_token.as_deref()
    }

    /// The public Quick Tunnel URL, if Cloudflare was enabled.
    pub fn cloudflare_url(&self) -> Option<&str> {
        self.cloudflare_url.as_deref()
    }

    /// Update the shared policy and mirror it into the process-wide node state
    /// used by utility tools such as `mesh_status`.
    pub fn set_read_only(&self, read_only: bool) {
        let policy = {
            let mut policy = lock_policy(&self.policy);
            policy.read_only = read_only;
            policy.clone()
        };
        node_tools::initialize_node_state(policy);
    }

    /// Total number of MCP `tools/call` requests handled by this server instance.
    pub fn tool_calls_count(&self) -> u64 {
        self.tool_calls.load(Ordering::Relaxed)
    }

    /// Update the landing page language (`"ru"` or `"en"`) live without restarting.
    pub fn set_language(&self, lang: &str) {
        let normalized = crate::landing::normalize_lang(lang);
        let mut current = lock_lang(&self.landing_lang);
        *current = normalized.to_string();
    }

    /// Current landing page language (`"ru"` or `"en"`).
    pub fn language(&self) -> String {
        lock_lang(&self.landing_lang).clone()
    }

    /// Update the active workspace path live without restarting the server.
    pub fn set_workspace(&self, workspace: PathBuf) {
        let policy = {
            let mut policy = lock_policy(&self.policy);
            policy.workspace = workspace;
            policy.clone()
        };
        node_tools::initialize_node_state(policy);
    }

    /// Pause or resume the node live.
    pub fn set_paused(&self, paused: bool) {
        let mut state = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.paused = paused;
    }

    /// Toggle whether remote MCP/cabinet callers may mutate node switches.
    pub fn set_remote_control(&self, enabled: bool) {
        let mut state = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.remote_control = enabled;
    }

    /// Configure container isolation (Docker/Podman sandbox) state live.
    pub fn set_sandbox(&self, enabled: bool, network: bool) {
        let workspace = lock_policy(&self.policy).workspace.clone();
        let mut state = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.sandbox = if enabled {
            Some(node_tools::SandboxState {
                enabled: true,
                workspace: Some(workspace),
                runtime: "workspace-guard".to_string(),
                container: String::new(),
                network,
            })
        } else {
            None
        };
    }

    /// Snapshot of the live runtime policy and switches:
    /// `(read_only, workspace, paused, remote_control, sandbox_enabled, sandbox_network)`.
    pub fn runtime_snapshot(&self) -> (bool, PathBuf, bool, bool, bool, bool) {
        let (read_only, workspace) = {
            let policy = lock_policy(&self.policy);
            (policy.read_only, policy.workspace.clone())
        };
        let state = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sandbox_enabled, sandbox_network) = match &state.sandbox {
            Some(sb) => (sb.enabled, sb.network),
            None => (false, false),
        };
        (
            read_only,
            workspace,
            state.paused,
            state.remote_control,
            sandbox_enabled,
            sandbox_network,
        )
    }

    /// Notify all active SSE MCP sessions that the tool list has changed.
    pub fn notify_tools_list_changed(&self) {
        broadcast_tools_list_changed(&self.sessions);
    }

    /// Stop the HTTP server, shut down the Quick Tunnel (if any), and wait for
    /// the server task to emit [`NodeEvent::Stopped`].
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
        match self.join_handle.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("rhm-node server task failed: {error}")),
        }
    }

    /// Wait for the server task to finish without initiating shutdown.
    pub async fn wait(self) -> anyhow::Result<()> {
        let NodeHandle {
            join_handle,
            shutdown_tx,
            ..
        } = self;
        // Keep the sender alive so waiting does not itself trigger shutdown.
        let _keep_alive = shutdown_tx;
        match join_handle.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("rhm-node server task failed: {error}")),
        }
    }
}

async fn bind_with_port_fallback(host: &str, requested_port: u16) -> anyhow::Result<TcpListener> {
    match TcpListener::bind((host, requested_port)).await {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == io::ErrorKind::AddrInUse && requested_port != 0 => {
            let start = requested_port.saturating_add(1);
            let end = requested_port.saturating_add(32);
            if start > requested_port {
                for candidate in start..=end {
                    match TcpListener::bind((host, candidate)).await {
                        Ok(listener) => {
                            let actual_port = listener
                                .local_addr()
                                .map(|addr| addr.port())
                                .unwrap_or(candidate);
                            tracing::warn!(
                                host = %host,
                                requested_port,
                                bound_port = actual_port,
                                "requested port already in use; bound to next available port"
                            );
                            return Ok(listener);
                        }
                        Err(candidate_err) if candidate_err.kind() == io::ErrorKind::AddrInUse => {
                            continue;
                        }
                        Err(candidate_err) => return Err(candidate_err.into()),
                    }
                }
            }

            let listener = TcpListener::bind((host, 0)).await?;
            let actual_port = listener.local_addr()?.port();
            tracing::warn!(
                host = %host,
                requested_port,
                bound_port = actual_port,
                "requested port and fallback range already in use; bound to OS-assigned port"
            );
            Ok(listener)
        }
        Err(err) => Err(err.into()),
    }
}

/// Start the embedded MCP server and return a handle to the running instance.
///
/// Binding to port `0` is supported: the actual bound port is reported through
/// [`NodeEvent::Listening`], [`NodeHandle::local_addr`], and used by the
/// Tailscale Funnel and Cloudflare Quick Tunnel integrations.
pub async fn start_node(
    config: NodeConfig,
    on_event: Option<EventCallback>,
) -> anyhow::Result<NodeHandle> {
    let NodeConfig {
        host,
        port,
        workspace,
        read_only,
        write_roots,
        no_shell,
        token,
        no_auth,
        server_name,
        funnel,
        cloudflare,
        opentunnel,
        token_file,
        state_dir,
        ..
    } = config;

    let mut policy = NodePolicy {
        read_only,
        allow_shell: !no_shell,
        ..NodePolicy::default()
    };
    if let Some(workspace) = workspace {
        policy.workspace = workspace;
    }
    if !write_roots.is_empty() {
        policy.write_roots = write_roots;
    }
    if let Some(server_name) = server_name {
        policy.server_name = server_name;
    } else {
        policy.server_name = with_mcp_suffix(&policy.server_name);
    }

    // Utility tools (`mesh_status`, `system_vitals`, ...) keep a process-wide
    // view too; `node_control` keeps it in sync with the shared request policy.
    node_tools::initialize_node_state(policy.clone());
    rhm_core::updater::start_background_update_checker();
    let server_name = policy.server_name.clone();

    let explicit_token = token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty());
    let effective_token = if no_auth {
        None
    } else if explicit_token.is_some() {
        explicit_token
    } else if !token_file.as_os_str().is_empty() {
        Some(load_or_create_token(&token_file)?)
    } else {
        None
    };

    // SEC-A6: never fall back to an unauthenticated "open" mode. Authentication
    // is enabled by default, so starting without any effective bearer token is
    // a configuration error rather than a silent downgrade.
    if !no_auth && effective_token.is_none() {
        anyhow::bail!(
            "refusing to start with authentication enabled but no bearer token: \
             provide --token, configure a token file, or explicitly opt into --no-auth"
        );
    }

    let password_store = Arc::new(PasswordStore::load(&token_file));
    let mut state =
        AppState::with_password_store(policy, effective_token.clone(), no_auth, password_store);
    state.on_event = on_event.clone();
    state.strict_header_auth = auth::strict_header_auth_env_enabled();
    state.trust_cf_headers = cloudflare;
    state.trust_tailscale_headers = funnel;
    // `state.token` is guaranteed to be `Some` here: the fail-closed check
    // above rejects every non-`no_auth` configuration without a token.
    let auth_mode = if state.no_auth { "no-auth" } else { "bearer" }.to_string();
    let shared_policy = Arc::clone(&state.policy);
    let sessions = Arc::clone(&state.sessions);
    let streamable_sse_buffer = Arc::clone(&state.streamable_sse_buffer);
    let tool_calls = Arc::clone(&state.tool_calls);
    let landing_lang = Arc::clone(&state.landing_lang);
    let bound_port = Arc::clone(&state.bound_port);
    let requested_port = Arc::clone(&state.requested_port);
    requested_port.store(port, Ordering::Relaxed);
    let public_url = Arc::clone(&state.public_url);
    let mcp_proxy = Arc::clone(&state.mcp_proxy);
    let app = build_router(state);

    let listener = bind_with_port_fallback(&host, port).await?;
    let bound_addr = listener.local_addr()?;
    let bound_port_val = bound_addr.port();
    bound_port.store(bound_port_val, Ordering::Relaxed);
    let port_drifted = port != 0 && bound_port_val != port;
    if port_drifted {
        tracing::warn!(
            host = %host,
            requested_port = port,
            bound_port = bound_port_val,
            %bound_addr,
            "rhm-node listening on drifted port after AddrInUse fallback; health and control metadata updated to bound_port"
        );
    }
    tracing::info!(
        %bound_addr,
        auth = %auth_mode,
        server = %server_name,
        funnel,
        cloudflare,
        opentunnel,
        "rhm-node listening"
    );

    let runtime_info = runtime_info::RuntimeInfo {
        requested_port: port,
        bound_port: bound_port_val,
        port_drifted,
        host: host.clone(),
        pid: std::process::id(),
        started_at_unix_ms: runtime_info::now_unix_ms(),
        mcp_url: runtime_info::build_local_mcp_url(&host, bound_addr),
    };
    let mut runtime_guard = runtime_info::persist_runtime_info(&runtime_info);

    emit_event(
        on_event.as_ref(),
        NodeEvent::Listening {
            addr: bound_addr,
            server_name: server_name.clone(),
            auth_mode: auth_mode.clone(),
            bearer_token: effective_token.clone(),
        },
    );

    if funnel {
        let funnel_hostname = with_mcp_suffix(&server_name);
        let funnel_token = effective_token.as_deref().unwrap_or("");
        let state_dir = state_dir.as_deref().and_then(|path| path.to_str());
        tracing::info!(
            hostname = %funnel_hostname,
            port = bound_port_val,
            token_file = %token_file.display(),
            state_dir = state_dir.unwrap_or("<default>"),
            "starting Tailscale Funnel via tsnet (watch output for login URL if not yet authorized)"
        );
        emit_event(
            on_event.as_ref(),
            NodeEvent::TailscaleStarting {
                hostname: funnel_hostname.clone(),
                port: bound_port_val,
            },
        );

        let public_url_ts = Arc::clone(&public_url);
        let on_node_event = on_event.clone();
        let tailscale_callback: Option<crate::tailscale_ffi::TailscaleEventCallback> =
            Some(Arc::new(move |event| {
                let node_event = match event {
                    crate::tailscale_ffi::TailscaleEvent::State(state) => {
                        NodeEvent::TailscaleState { state }
                    }
                    crate::tailscale_ffi::TailscaleEvent::AuthUrl(url) => {
                        NodeEvent::TailscaleAuthUrl { url }
                    }
                    crate::tailscale_ffi::TailscaleEvent::FunnelReady(url) => {
                        *lock_public_url(&public_url_ts) = Some(url.clone());
                        rhm_core::shares::set_public_base_url(Some(url.clone()));
                        let mcp_url = format!("{url}/mcp");
                        NodeEvent::TailscaleReady { url, mcp_url }
                    }
                    crate::tailscale_ffi::TailscaleEvent::Error(message) => {
                        NodeEvent::TailscaleError { message }
                    }
                };
                if let Some(ref cb) = on_node_event {
                    cb(node_event);
                }
            }));

        crate::tailscale_ffi::spawn_funnel_ex(
            &funnel_hostname,
            "",
            state_dir,
            bound_port_val,
            funnel_token,
            tailscale_callback,
        );
    }

    let (cloudflare_handle, cloudflare_url) = if cloudflare {
        tracing::info!(
            port = bound_port_val,
            "starting in-process Cloudflare Quick Tunnel (QUIC + capnp-RPC, no cloudflared binary)"
        );
        let handle = cloudflare_quick_tunnel::QuickTunnelManager::new(bound_port_val)
            .start()
            .await?;
        let url = handle.url.clone();
        let edge = handle.location.clone();
        *lock_public_url(&public_url) = Some(url.clone());
        rhm_core::shares::set_public_base_url(Some(url.clone()));
        tracing::info!(
            url = %url,
            edge = %edge,
            "Cloudflare Quick Tunnel active"
        );
        emit_event(
            on_event.as_ref(),
            NodeEvent::CloudflareReady {
                url: url.clone(),
                mcp_url: format!("{url}/mcp"),
                edge,
            },
        );
        (Some(handle), Some(url))
    } else {
        (None, None)
    };

    let opentunnel_handle = if opentunnel {
        let ot_cfg = crate::opentunnel_client::OpenTunnelConfig::for_node(
            bound_port_val,
            state_dir.as_deref(),
        );
        tracing::info!(
            port = bound_port_val,
            storage = %ot_cfg.storage_dir.display(),
            api = ot_cfg.api_url.as_deref().unwrap_or("https://opentunnel.xyz"),
            "starting in-process OpenTunnel blind TLS bridge"
        );
        Some(crate::opentunnel_client::spawn_opentunnel(
            ot_cfg,
            Arc::clone(&public_url),
            on_event.clone(),
        ))
    } else {
        None
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    // Detached SSE sessions and expired Streamable HTTP grace buffers are
    // evicted by a lightweight periodic reaper so transient disconnects can
    // reconnect within the grace period without leaking entries.
    let (reaper_stop_tx, reaper_stop_rx) = oneshot::channel::<()>();
    tokio::spawn(run_session_reaper(
        Arc::clone(&sessions),
        streamable_sse_buffer,
        reaper_stop_rx,
    ));
    let task_events = on_event;
    let join_handle = tokio::spawn(async move {
        let serve_result = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await;

        // Stop the session reaper now that the HTTP server has exited.
        drop(reaper_stop_tx);

        if funnel {
            crate::tailscale_ffi::stop_funnel();
        }

        if let Some(handle) = cloudflare_handle {
            if let Err(error) = handle.shutdown().await {
                tracing::warn!(%error, "failed to shut down Cloudflare Quick Tunnel");
            }
        }

        if let Some(handle) = opentunnel_handle {
            handle.shutdown().await;
        }

        if let Some(ref mut guard) = runtime_guard {
            guard.cleanup();
        }
        drop(runtime_guard);

        rhm_core::shares::set_public_base_url(None);
        emit_event(task_events.as_ref(), NodeEvent::Stopped);
        serve_result?;
        Ok::<(), anyhow::Error>(())
    });

    Ok(NodeHandle {
        local_addr: bound_addr,
        requested_port: port,
        server_name,
        auth_mode,
        bearer_token: effective_token,
        cloudflare_url,
        policy: shared_policy,
        sessions,
        tool_calls,
        landing_lang,
        mcp_proxy,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

#[derive(Clone)]
pub(super) struct AppState {
    /// Shared with every request so `node_control` changes survive the request.
    pub(super) policy: Arc<Mutex<NodePolicy>>,
    pub(super) token: Option<Arc<str>>,
    pub(super) no_auth: bool,
    pub(super) sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    pub(super) active_sse_streams: Arc<AtomicUsize>,
    pub(super) streamable_sse_buffer: Arc<StreamableSseBuffer>,
    pub(super) tool_calls: Arc<AtomicU64>,
    pub(super) landing_lang: Arc<Mutex<String>>,
    pub(super) bound_port: Arc<AtomicU16>,
    pub(super) requested_port: Arc<AtomicU16>,
    pub(super) public_url: Arc<Mutex<Option<String>>>,
    pub(super) on_event: Option<EventCallback>,
    pub(super) password_store: Arc<PasswordStore>,
    pub(super) web_sessions: Arc<WebSessionStore>,
    pub(super) auth_rate_limiter: Arc<AuthRateLimiter>,
    /// When enabled, bearer tokens are only accepted from the `Authorization`
    /// header; `?token=` query authentication is ignored.
    pub(super) strict_header_auth: bool,
    pub(super) trust_cf_headers: bool,
    pub(super) trust_tailscale_headers: bool,
    pub(super) recent_logs: Arc<Mutex<VecDeque<Value>>>,
    /// Small bounded LRU of rendered `(mcp endpoint url, qr svg)` pairs.
    pub(super) qr_svg_cache: Arc<Mutex<Vec<(String, String)>>>,
    pub(super) mcp_proxy: Arc<mcp_proxy::McpProxyManager>,
}

fn initial_landing_lang() -> String {
    let raw = std::env::var("RHM_LANG").unwrap_or_default();
    crate::landing::normalize_lang(&raw).to_string()
}

impl AppState {
    #[cfg(test)]
    pub(super) fn new(policy: NodePolicy, token: Option<String>, no_auth: bool) -> Self {
        let mut state =
            Self::with_password_store(policy, token, no_auth, Arc::new(PasswordStore::in_memory()));
        // Unit tests must be deterministic regardless of the ambient
        // environment; tests opt in explicitly via `with_strict_header_auth`.
        state.strict_header_auth = false;
        state
    }

    /// Internal test helper for opting into strict header-only auth.
    #[cfg(test)]
    pub(super) fn with_strict_header_auth(mut self, enabled: bool) -> Self {
        self.strict_header_auth = enabled;
        self
    }

    /// Internal test helper for injecting a custom Streamable HTTP SSE buffer.
    #[cfg(test)]
    pub(super) fn with_sse_buffer(mut self, buffer: Arc<StreamableSseBuffer>) -> Self {
        self.streamable_sse_buffer = buffer;
        self
    }

    pub(super) fn with_password_store(
        policy: NodePolicy,
        token: Option<String>,
        no_auth: bool,
        password_store: Arc<PasswordStore>,
    ) -> Self {
        let token = token
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
            .map(Arc::<str>::from);
        Self {
            policy: Arc::new(Mutex::new(policy)),
            token,
            no_auth,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_sse_streams: Arc::new(AtomicUsize::new(0)),
            streamable_sse_buffer: Arc::new(StreamableSseBuffer::default()),
            tool_calls: Arc::new(AtomicU64::new(0)),
            landing_lang: Arc::new(Mutex::new(initial_landing_lang())),
            bound_port: Arc::new(AtomicU16::new(0)),
            requested_port: Arc::new(AtomicU16::new(0)),
            public_url: Arc::new(Mutex::new(None)),
            on_event: None,
            password_store,
            web_sessions: Arc::new(WebSessionStore::new()),
            auth_rate_limiter: Arc::new(AuthRateLimiter::new()),
            strict_header_auth: false,
            trust_cf_headers: false,
            trust_tailscale_headers: false,
            recent_logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_RECENT_LOGS))),
            qr_svg_cache: Arc::new(Mutex::new(Vec::new())),
            mcp_proxy: Arc::new(mcp_proxy::McpProxyManager::new()),
        }
    }

    /// Verify a 2FA credential via [`PasswordStore::verify`], which reuses its
    /// internal positive-verification TTL cache so the stretched SHA-256 hash
    /// is not recomputed for every request.
    pub(super) async fn verify_two_factor_password(&self, password: &str) -> bool {
        let password_store = Arc::clone(&self.password_store);
        let candidate = password.to_string();
        tokio::task::spawn_blocking(move || password_store.verify(&candidate))
            .await
            .unwrap_or(false)
    }

    /// Invalidate every cached 2FA verification after a password change.
    pub(super) fn invalidate_two_factor_cache(&self) {
        self.password_store.clear_verify_cache();
    }

    pub(super) fn notify_tools_list_changed(&self) {
        broadcast_tools_list_changed(&self.sessions);
    }
}

pub(super) fn lock_policy(policy: &Mutex<NodePolicy>) -> MutexGuard<'_, NodePolicy> {
    policy
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn lock_sessions(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
) -> MutexGuard<'_, HashMap<String, SessionEntry>> {
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn lock_lang(lang: &Mutex<String>) -> MutexGuard<'_, String> {
    lang.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn lock_public_url(url: &Mutex<Option<String>>) -> MutexGuard<'_, Option<String>> {
    url.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn lock_recent_logs(logs: &Mutex<VecDeque<Value>>) -> MutexGuard<'_, VecDeque<Value>> {
    logs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn first_header_token(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn is_valid_public_host(host: &str) -> bool {
    !host.is_empty()
        && !host.chars().any(|ch| {
            ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '@' | '?' | '#' | '\\')
        })
}

pub(super) fn public_base_from_request(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    trust_tailscale_headers: bool,
    trust_cf_headers: bool,
    fallback_port: u16,
) -> String {
    let port = if fallback_port == 0 {
        18096
    } else {
        fallback_port
    };
    let trust_forwarded = peer_addr.is_some_and(|addr| addr.ip().is_loopback())
        && (trust_tailscale_headers || trust_cf_headers);
    let forwarded_host = if trust_forwarded {
        first_header_token(headers, "x-forwarded-host").filter(|host| is_valid_public_host(host))
    } else {
        None
    };
    let header_host = first_header_token(headers, header::HOST.as_str())
        .filter(|host| is_valid_public_host(host));
    let host = forwarded_host
        .or(header_host)
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    let host_without_port = host
        .strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
        .unwrap_or_else(|| host.split(':').next().unwrap_or(&host))
        .to_ascii_lowercase();
    let default_proto = if host_without_port.ends_with(".ts.net")
        || host_without_port.ends_with(".trycloudflare.com")
        || host_without_port.ends_with(".opentunnel.xyz")
    {
        "https"
    } else {
        "http"
    };
    let proto = if trust_forwarded {
        first_header_token(headers, "x-forwarded-proto")
            .map(|proto| proto.to_ascii_lowercase())
            .filter(|proto| matches!(proto.as_str(), "http" | "https"))
            .unwrap_or_else(|| default_proto.to_string())
    } else {
        default_proto.to_string()
    };
    format!("{proto}://{host}")
}

/// Resolve the public base URL for a request against the live `AppState`.
///
/// In addition to well-known HTTPS tunnel suffixes (`.ts.net`, `.trycloudflare.com`,
/// `.opentunnel.xyz`), upgrades `http://` to `https://` when the request `Host`
/// matches an actively advertised `https://` `state.public_url` (e.g. a
/// self-hosted OpenTunnel relay via `OPENTUNNEL_API`), while leaving direct
/// loopback requests on `http://`.
pub(super) fn public_base_for_state(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> String {
    let base = public_base_from_request(
        headers,
        peer_addr,
        state.trust_tailscale_headers,
        state.trust_cf_headers,
        state.bound_port.load(Ordering::Relaxed),
    );
    if let Some(rest) = base.strip_prefix("http://") {
        if let Some(configured) = lock_public_url(&state.public_url).as_deref() {
            if let Some(configured_host) = configured
                .strip_prefix("https://")
                .map(|s| s.split('/').next().unwrap_or(s))
            {
                if configured_host.eq_ignore_ascii_case(rest) {
                    return format!("https://{rest}");
                }
            }
        }
    }
    base
}

#[cfg(test)]
pub(super) fn public_base_from_headers(headers: &HeaderMap, fallback_port: u16) -> String {
    public_base_from_request(headers, None, false, false, fallback_port)
}

pub(super) fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(web::root_handler))
        .route("/health", get(web::health))
        .route("/api/web/login", post(web::web_login))
        .route("/api/web/logout", post(web::web_logout))
        .route("/api/web/state", get(web::web_state))
        .route("/api/web/control", post(web::web_control))
        .route("/api/web/runs/{id}", get(web::web_run_detail))
        .route("/api/web/logs/{id}", get(web::web_log_detail))
        .route("/share/{slug}", get(web::share_root_handler))
        .route("/share/{slug}/", get(web::share_root_handler))
        .route("/share/{slug}/{*rest}", get(web::share_subpath_handler))
        .route("/sse", get(sse::sse_messages))
        .route("/messages", post(mcp::mcp_rpc))
        .route(
            "/mcp",
            get(sse::sse_mcp)
                .post(mcp::mcp_rpc)
                .delete(sse::delete_session),
        )
        .route(
            "/mcp/{slug}",
            get(mcp_proxy::proxy_mcp_get)
                .post(mcp_proxy::proxy_mcp_post)
                .delete(mcp_proxy::proxy_mcp_delete),
        )
        .route("/local/control", post(local_control::local_control))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::origin_gate_middleware,
        ))
        .layer(middleware::from_fn(compression::compression_middleware))
        .with_state(state)
}

fn with_mcp_suffix(base_name: &str) -> String {
    let trimmed = base_name.trim();
    if trimmed.to_ascii_lowercase().ends_with("-mcp") {
        trimmed.to_string()
    } else {
        format!("{trimmed}-mcp")
    }
}

fn load_or_create_token(path: &Path) -> anyhow::Result<String> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            // Tighten a token file created by an older build (or by hand)
            // before handing the credential to the server.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            }
            return Ok(trimmed.to_string());
        }
    }
    let token = Uuid::new_v4().to_string();
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    write_private_token_file(path, &token)?;
    Ok(token)
}

/// SEC-A9: persist the bearer token with owner-only permissions on Unix. The
/// file is opened with mode `0600` at creation time and then re-chmodded so a
/// pre-existing wider mode is tightened as well.
fn write_private_token_file(path: &Path, token: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(format!("{token}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{token}\n"))
    }
}
