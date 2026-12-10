//! Reusable MCP server engine shared by the CLI binary and native bindings.
//!
//! The public surface is [`NodeConfig`], [`NodeEvent`], [`EventCallback`],
//! [`NodeHandle`] and [`start_node`]. Everything else in this module is an
//! implementation detail of the HTTP/SSE transport.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body, HttpBody};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use rhm_core::node_tools;
use rhm_core::orchestrator::AgentState;
use rhm_core::policy::NodePolicy;
use rhm_core::protocol::{JsonRpcRequest, JsonRpcResponse};
use rhm_core::tools;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::auth_2fa::{AuthRateLimiter, PasswordStore, WebSessionStore};

const MCP_SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "2024-11-05";
const SESSION_CHANNEL_CAPACITY: usize = 64;
const MAX_SESSIONS: usize = 256;
const MAX_ACTIVE_SSE_STREAMS: usize = 64;
/// Detached sessions kept alive for a short grace period so a dropped SSE
/// connection can reconnect without receiving `404 Not Found`. This cap is a
/// hard bound independent of the total session cap.
const MAX_DETACHED_SESSIONS: usize = 64;
const SESSION_DETACH_GRACE: Duration = Duration::from_secs(300);
const SESSION_REAPER_INTERVAL: Duration = Duration::from_secs(15);
const SESSION_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
const MAX_RECENT_LOGS: usize = 60;
const WEB_SESSION_COOKIE_NAME: &str = "rhm_web_session";
const WEB_SESSION_MAX_AGE_SECS: u64 = 12 * 3600;
/// Cadence of the MCP `notifications/progress` heartbeats emitted while an
/// `orchestrator_jobs` wait blocks its `tools/call` response. The frames keep
/// MCP clients' idle-timeout watchdogs fed on long waits.
const WAIT_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
/// Run-snapshot width used to build heartbeat status lines: the orchestrator's
/// full run-ring capacity, so a heartbeat always sees every tracked run.
const WAIT_PROGRESS_RUN_LIMIT: usize = rhm_core::orchestrator::runs::MAX_RUNS;
/// Keep-alive SSE comment cadence for upgraded Streamable HTTP `POST /mcp`
/// `tools/call` responses so proxies and clients keep idle connections open.
const STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const GZIP_MIN_BYTES: u64 = 128;
const GZIP_MAX_BYTES: u64 = 8 * 1024 * 1024;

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

fn next_tool_call_id() -> u64 {
    TOOL_CALL_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Callback invoked for every [`NodeEvent`].
pub type EventCallback = Arc<dyn Fn(NodeEvent) + Send + Sync>;

fn emit_event(callback: Option<&EventCallback>, event: NodeEvent) {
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
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<anyhow::Result<()>>,
}

impl NodeHandle {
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
    state.strict_header_auth = strict_header_auth_env_enabled();
    state.trust_cf_headers = cloudflare;
    state.trust_tailscale_headers = funnel;
    // `state.token` is guaranteed to be `Some` here: the fail-closed check
    // above rejects every non-`no_auth` configuration without a token.
    let auth_mode = if state.no_auth { "no-auth" } else { "bearer" }.to_string();
    let shared_policy = Arc::clone(&state.policy);
    let sessions = Arc::clone(&state.sessions);
    let tool_calls = Arc::clone(&state.tool_calls);
    let landing_lang = Arc::clone(&state.landing_lang);
    let bound_port = Arc::clone(&state.bound_port);
    let requested_port = Arc::clone(&state.requested_port);
    requested_port.store(port, Ordering::Relaxed);
    let public_url = Arc::clone(&state.public_url);
    let app = build_router(state);

    let listener = bind_with_port_fallback(&host, port).await?;
    let bound_addr = listener.local_addr()?;
    bound_port.store(bound_addr.port(), Ordering::Relaxed);
    if port != 0 && bound_addr.port() != port {
        tracing::warn!(
            host = %host,
            requested_port = port,
            bound_port = bound_addr.port(),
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
        "rhm-node listening"
    );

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
            port = bound_addr.port(),
            token_file = %token_file.display(),
            state_dir = state_dir.unwrap_or("<default>"),
            "starting Tailscale Funnel via tsnet (watch output for login URL if not yet authorized)"
        );
        emit_event(
            on_event.as_ref(),
            NodeEvent::TailscaleStarting {
                hostname: funnel_hostname.clone(),
                port: bound_addr.port(),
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
            bound_addr.port(),
            funnel_token,
            tailscale_callback,
        );
    }

    let (cloudflare_handle, cloudflare_url) = if cloudflare {
        tracing::info!(
            port = bound_addr.port(),
            "starting in-process Cloudflare Quick Tunnel (QUIC + capnp-RPC, no cloudflared binary)"
        );
        let handle = cloudflare_quick_tunnel::QuickTunnelManager::new(bound_addr.port())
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

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    // Detached SSE sessions are evicted by a lightweight periodic reaper so
    // transient disconnects can reconnect within the grace period without
    // leaking session entries or channels. The task stops when serving stops.
    let (reaper_stop_tx, reaper_stop_rx) = oneshot::channel::<()>();
    tokio::spawn(run_session_reaper(Arc::clone(&sessions), reaper_stop_rx));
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
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

struct SsePayload {
    event: Option<&'static str>,
    data: String,
}

struct SessionEntry {
    tx: mpsc::Sender<SsePayload>,
    rx: Option<mpsc::Receiver<SsePayload>>,
    streaming: bool,
    created_at: Instant,
    last_seen: Instant,
    generation: u64,
    /// Set when the active stream drops. While set, the entry is kept for
    /// [`SESSION_DETACH_GRACE`] so a transient TCP/proxy drop can reconnect.
    detached_at: Option<Instant>,
}

/// Removes an SSE session from the registry when its response stream is dropped.
struct SessionGuard {
    id: String,
    generation: u64,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl SessionGuard {
    fn new(
        id: String,
        generation: u64,
        sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    ) -> Self {
        Self {
            id,
            generation,
            sessions,
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut sessions = lock_sessions(&self.sessions);
        let now = Instant::now();
        {
            // Only act on the exact session incarnation this guard represents.
            // A stale guard (superseded by a soft reconnect) must not delete or
            // detach the newer stream, and a recreated session under the same
            // id must be left untouched too.
            let Some(entry) = sessions.get_mut(&self.id) else {
                return;
            };
            if entry.generation != self.generation || !entry.streaming {
                return;
            }
            entry.streaming = false;
            entry.detached_at = Some(now);
            entry.last_seen = now;
            // Replace the dead channel so a reconnect within the grace period
            // can attach without waiting for the old receiver to be polled.
            let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
            entry.tx = tx;
            entry.rx = Some(rx);
        }
        // The grace period never raises the session cap: evict the oldest
        // detached sessions immediately when churn crosses the hard limit.
        evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);
    }
}

/// Reserves one slot in the bounded active-SSE-stream pool and releases it when
/// the response stream (and therefore this guard) is dropped.
struct SseStreamGuard(Arc<AtomicUsize>);

impl SseStreamGuard {
    fn acquire(counter: Arc<AtomicUsize>) -> Option<Self> {
        let mut active = counter.load(Ordering::Acquire);
        loop {
            if active >= MAX_ACTIVE_SSE_STREAMS {
                return None;
            }
            match counter.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(counter)),
                Err(next) => active = next,
            }
        }
    }
}

impl Drop for SseStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Successful 2FA verifications are cached for a short window so the 100k-round
/// password hash is not recomputed for every MCP tool call. The cache is keyed
/// by SHA-256 over the candidate credential plus the password generation
/// counter and is invalidated whenever the password is set or cleared.
const TWO_FACTOR_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_TWO_FACTOR_CACHE_ENTRIES: usize = 256;

#[derive(Default)]
struct TwoFactorVerificationCache {
    verified_at: HashMap<[u8; 32], Instant>,
}

impl TwoFactorVerificationCache {
    fn contains(&mut self, key: &[u8; 32]) -> bool {
        let Some(verified_at) = self.verified_at.get(key).copied() else {
            return false;
        };
        if Instant::now().saturating_duration_since(verified_at) < TWO_FACTOR_CACHE_TTL {
            return true;
        }
        self.verified_at.remove(key);
        false
    }

    fn insert(&mut self, key: [u8; 32]) {
        let now = Instant::now();
        self.verified_at.retain(|_, verified_at| {
            now.saturating_duration_since(*verified_at) < TWO_FACTOR_CACHE_TTL
        });
        while self.verified_at.len() >= MAX_TWO_FACTOR_CACHE_ENTRIES {
            let oldest = self
                .verified_at
                .iter()
                .min_by_key(|(_, verified_at)| **verified_at)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => {
                    self.verified_at.remove(&key);
                }
                None => break,
            }
        }
        self.verified_at.insert(key, now);
    }

    fn clear(&mut self) {
        self.verified_at.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.verified_at.len()
    }
}

/// Cache key for one verified 2FA credential. Including the password
/// generation means a password change immediately partitions the cache even
/// before the old entries are dropped.
fn two_factor_cache_key(generation: u64, credential: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rhm-2fa-verified-v1\0");
    hasher.update(generation.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(credential.as_bytes());
    hasher.finalize().into()
}

#[derive(Clone)]
struct AppState {
    /// Shared with every request so `node_control` changes survive the request.
    policy: Arc<Mutex<NodePolicy>>,
    token: Option<Arc<str>>,
    no_auth: bool,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    active_sse_streams: Arc<AtomicUsize>,
    tool_calls: Arc<AtomicU64>,
    landing_lang: Arc<Mutex<String>>,
    bound_port: Arc<AtomicU16>,
    requested_port: Arc<AtomicU16>,
    public_url: Arc<Mutex<Option<String>>>,
    on_event: Option<EventCallback>,
    password_store: Arc<PasswordStore>,
    /// Bumped whenever the 2FA password changes so cached verifications from
    /// the previous credential cannot be reused.
    password_generation: Arc<AtomicU64>,
    two_factor_cache: Arc<Mutex<TwoFactorVerificationCache>>,
    web_sessions: Arc<WebSessionStore>,
    auth_rate_limiter: Arc<AuthRateLimiter>,
    /// When enabled, bearer tokens are only accepted from the `Authorization`
    /// header; `?token=` query authentication is ignored.
    strict_header_auth: bool,
    trust_cf_headers: bool,
    trust_tailscale_headers: bool,
    recent_logs: Arc<Mutex<VecDeque<Value>>>,
    /// Small bounded LRU of rendered `(mcp endpoint url, qr svg)` pairs. The
    /// QR payload only changes when the public URL or token changes, so
    /// repeated `/api/web/state` polls reuse the cached SVG instead of
    /// re-running `qrcode` generation every ~2s. Multiple slots keep
    /// alternating `localhost` and Tailscale/Cloudflare URLs from thrashing
    /// the cache.
    qr_svg_cache: Arc<Mutex<Vec<(String, String)>>>,
}

fn initial_landing_lang() -> String {
    let raw = std::env::var("RHM_LANG").unwrap_or_default();
    crate::landing::normalize_lang(&raw).to_string()
}

impl AppState {
    #[cfg(test)]
    fn new(policy: NodePolicy, token: Option<String>, no_auth: bool) -> Self {
        let mut state =
            Self::with_password_store(policy, token, no_auth, Arc::new(PasswordStore::in_memory()));
        // Unit tests must be deterministic regardless of the ambient
        // environment; tests opt in explicitly via `with_strict_header_auth`.
        state.strict_header_auth = false;
        state
    }

    /// Internal test helper for opting into strict header-only auth.
    #[cfg(test)]
    fn with_strict_header_auth(mut self, enabled: bool) -> Self {
        self.strict_header_auth = enabled;
        self
    }

    fn with_password_store(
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
            tool_calls: Arc::new(AtomicU64::new(0)),
            landing_lang: Arc::new(Mutex::new(initial_landing_lang())),
            bound_port: Arc::new(AtomicU16::new(0)),
            requested_port: Arc::new(AtomicU16::new(0)),
            public_url: Arc::new(Mutex::new(None)),
            on_event: None,
            password_store,
            password_generation: Arc::new(AtomicU64::new(0)),
            two_factor_cache: Arc::new(Mutex::new(TwoFactorVerificationCache::default())),
            web_sessions: Arc::new(WebSessionStore::new()),
            auth_rate_limiter: Arc::new(AuthRateLimiter::new()),
            strict_header_auth: false,
            trust_cf_headers: false,
            trust_tailscale_headers: false,
            recent_logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_RECENT_LOGS))),
            qr_svg_cache: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Verify a 2FA credential, reusing a recent successful verification so
    /// the expensive stretched SHA-256 hash only runs once per credential per
    /// [`TWO_FACTOR_CACHE_TTL`] window.
    async fn verify_two_factor_password(&self, password: &str) -> bool {
        let generation = self.password_generation.load(Ordering::Acquire);
        let cache_key = two_factor_cache_key(generation, password);
        {
            let mut cache = self
                .two_factor_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.contains(&cache_key) {
                return true;
            }
        }

        let password_store = Arc::clone(&self.password_store);
        let candidate = password.to_string();
        let verified = tokio::task::spawn_blocking(move || password_store.verify(&candidate))
            .await
            .unwrap_or(false);
        // Only cache when the password generation did not change while the hash
        // was being computed; otherwise the result belongs to a stale credential.
        if verified && self.password_generation.load(Ordering::Acquire) == generation {
            let mut cache = self
                .two_factor_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.insert(cache_key);
        }
        verified
    }

    /// Invalidate every cached 2FA verification after a password change.
    fn invalidate_two_factor_cache(&self) {
        self.password_generation.fetch_add(1, Ordering::AcqRel);
        self.two_factor_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn notify_tools_list_changed(&self) {
        broadcast_tools_list_changed(&self.sessions);
    }
}

fn broadcast_tools_list_changed(sessions: &Mutex<HashMap<String, SessionEntry>>) {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed"
    })
    .to_string();
    let senders: Vec<mpsc::Sender<SsePayload>> = lock_sessions(sessions)
        .values()
        .filter(|entry| entry.streaming)
        .map(|entry| entry.tx.clone())
        .collect();
    for sender in senders {
        let _ = sender.try_send(SsePayload {
            event: None,
            data: notification.clone(),
        });
    }
}

fn lock_policy(policy: &Mutex<NodePolicy>) -> MutexGuard<'_, NodePolicy> {
    policy
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_sessions(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
) -> MutexGuard<'_, HashMap<String, SessionEntry>> {
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_lang(lang: &Mutex<String>) -> MutexGuard<'_, String> {
    lang.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_public_url(url: &Mutex<Option<String>>) -> MutexGuard<'_, Option<String>> {
    url.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_recent_logs(logs: &Mutex<VecDeque<Value>>) -> MutexGuard<'_, VecDeque<Value>> {
    logs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn first_header_token(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn public_base_from_headers(headers: &HeaderMap, fallback_port: u16) -> String {
    let port = if fallback_port == 0 {
        18096
    } else {
        fallback_port
    };
    let host = first_header_token(headers, "x-forwarded-host")
        .or_else(|| first_header_token(headers, header::HOST.as_str()))
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    let host_without_port = host.split(':').next().unwrap_or(&host).to_ascii_lowercase();
    let proto = first_header_token(headers, "x-forwarded-proto")
        .map(|proto| proto.to_ascii_lowercase())
        .unwrap_or_else(|| {
            if host_without_port.ends_with(".ts.net")
                || host_without_port.ends_with(".trycloudflare.com")
            {
                "https".to_string()
            } else {
                "http".to_string()
            }
        });
    format!("{proto}://{host}")
}

/// Content-Security-Policy for the built-in Web UI. The page renders inline
/// `<script>`/`<style>` blocks and inline event handlers, so `'unsafe-inline'`
/// is required, but every directive is otherwise pinned to the node origin:
/// no third-party scripts, styles, frames, or XHR targets are allowed.
const WEB_UI_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
     font-src 'self' data:; object-src 'none'; base-uri 'self'; form-action 'self'; \
     frame-ancestors 'none'";

fn apply_web_ui_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(WEB_UI_CSP),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

fn web_app_response(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    auto_open_connect: bool,
) -> Response {
    let public_base = public_base_from_headers(headers, state.bound_port.load(Ordering::Relaxed));
    let lang = lock_lang(&state.landing_lang).clone();
    let server_name = lock_policy(&state.policy).server_name.clone();
    let two_factor_enabled = state.password_store.is_enabled();

    let has_valid_cookie = extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
        .is_some_and(|sid| state.web_sessions.validate(&sid));

    let (authenticated, token_verified, minted_session) = if has_valid_cookie {
        (true, true, None)
    } else {
        let token_ok = if state.no_auth {
            true
        } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
            let header_ok = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(bearer_credential)
                .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()));
            // Strict header-only mode must not mint a web session from the
            // `?token=` query parameter.
            let query_ok = !state.strict_header_auth
                && params.get("token").is_some_and(|provided| {
                    constant_time_eq(provided.as_bytes(), expected.as_bytes())
                });
            header_ok || query_ok
        } else {
            true
        };

        if token_ok && !two_factor_enabled {
            let sid = state.web_sessions.create();
            (true, true, Some(sid))
        } else if token_ok && two_factor_enabled {
            (false, true, None)
        } else {
            (false, false, None)
        }
    };

    let ctx = crate::landing::WebAppPageContext {
        server_name: &server_name,
        version: env!("CARGO_PKG_VERSION"),
        base_url: &public_base,
        lang: &lang,
        authenticated,
        token_verified,
        two_factor_enabled,
        no_auth: state.no_auth,
        auto_open_connect,
    };
    let html = crate::landing::render_web_app(&ctx);

    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    if let Some(sid) = minted_session {
        if let Ok(cookie) = set_session_cookie_header(&sid, https_session_active(state, headers)) {
            response.headers_mut().insert(header::SET_COOKIE, cookie);
        }
    }
    apply_web_ui_security_headers(&mut response);
    response
}

// ---------------------------------------------------------------------------
// Health / Root
// ---------------------------------------------------------------------------

async fn root_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(params): Query<HashMap<String, String>>,
    extensions: Extensions,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response(&state, &headers, &params, false);
    }
    // P1: non-browser `GET /` is a status probe, not an authenticated API. It
    // must expose exactly the same redacted payload as `/health` so the
    // workspace path, tunnel URL and server identity never leak to
    // unauthenticated external callers.
    Json(health_payload_for_request(
        &state,
        &headers,
        uri.query(),
        &extensions,
    ))
    .into_response()
}

async fn health(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    Json(health_payload_for_request(
        &state,
        &headers,
        uri.query(),
        &extensions,
    ))
    .into_response()
}

/// Return the full health payload only to direct loopback callers (local
/// CLI/TUI) or requests carrying valid node credentials; everyone else gets
/// the minimal liveness payload. `/` and `/health` share this decision.
fn health_payload_for_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    extensions: &Extensions,
) -> Value {
    let direct_loopback = headers.get(header::ORIGIN).is_none()
        && peer_addr_from_extensions(extensions).is_some_and(|addr| addr.ip().is_loopback())
        && is_direct_loopback_request(headers);
    if direct_loopback || health_request_is_authenticated(state, headers, query) {
        health_payload(state)
    } else {
        health_public_payload()
    }
}

/// Minimal liveness payload for unauthenticated non-loopback callers.
fn health_public_payload() -> Value {
    json!({
        "status": "ok",
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// `/health` accepts either a valid web session cookie or the node bearer
/// token (2FA stays a web-login concern; health checks never need it).
fn health_request_is_authenticated(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> bool {
    if extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
        .is_some_and(|sid| state.web_sessions.validate(&sid))
    {
        return true;
    }
    request_is_authorized(
        state.token.as_deref(),
        state.no_auth,
        headers,
        query,
        state.strict_header_auth,
    )
}

fn health_payload(state: &AppState) -> Value {
    let (server_name, read_only, workspace) = {
        let policy = lock_policy(&state.policy);
        (
            policy.server_name.clone(),
            policy.read_only,
            policy.workspace.to_string_lossy().into_owned(),
        )
    };
    let (paused, remote_control, sandbox_enabled, sandbox_network) = {
        let rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sandbox_enabled, sandbox_network) = match &rt.sandbox {
            Some(sb) => (sb.enabled, sb.network),
            None => (false, false),
        };
        (
            rt.paused,
            rt.remote_control,
            sandbox_enabled,
            sandbox_network,
        )
    };
    let active_sse_sessions = lock_sessions(&state.sessions)
        .values()
        .filter(|session| session.streaming)
        .count();
    let usage_today = state.tool_calls.load(Ordering::Relaxed);
    let public_url = lock_public_url(&state.public_url).clone();
    let language = lock_lang(&state.landing_lang).clone();

    let orch_summary = rhm_core::orchestrator::health_summary();
    let orch_snap = rhm_core::orchestrator::snapshot();
    let orchestrator_enabled = orch_summary
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(orch_snap.enabled);
    let orchestrator_harnesses = orch_summary
        .get("cli_harnesses_enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let orchestrator_endpoints = orch_summary
        .get("api_endpoints_enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let orchestrator_running = orch_summary
        .get("active_runs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cli_models: usize = orch_snap
        .cli_harnesses
        .iter()
        .filter(|h| h.enabled && h.detected)
        .map(|h| {
            if !h.allowed_models.is_empty() {
                h.allowed_models.len()
            } else if h.default_model.is_some() {
                1
            } else {
                0
            }
        })
        .sum();
    let api_models: usize = orch_snap
        .api_endpoints
        .iter()
        .filter(|e| e.enabled)
        .map(|e| {
            if !e.allowed_models.is_empty() {
                e.allowed_models.len()
            } else if !e.discovered_models.is_empty() {
                e.discovered_models.len()
            } else if e.default_model.is_some() {
                1
            } else {
                0
            }
        })
        .sum();
    let orchestrator_models = (cli_models + api_models) as u64;

    let bound_port = state.bound_port.load(Ordering::Relaxed);
    let requested_port = state.requested_port.load(Ordering::Relaxed);
    let port_drifted = requested_port != 0 && bound_port != 0 && bound_port != requested_port;

    json!({
        "status": "ok",
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "server": &server_name,
        "server_name": &server_name,
        "name": &server_name,
        "port": (bound_port != 0).then_some(bound_port),
        "bound_port": (bound_port != 0).then_some(bound_port),
        "requested_port": (requested_port != 0).then_some(requested_port),
        "port_drifted": port_drifted,
        "read_only": read_only,
        "workspace": workspace,
        "active_sse_sessions": active_sse_sessions,
        "paused": paused,
        "remote_control": remote_control,
        "sandbox_enabled": sandbox_enabled,
        "sandbox_network": sandbox_network,
        "usage_today": usage_today,
        "public_url": public_url,
        "language": language,
        "two_factor_enabled": state.password_store.is_enabled(),
        "orchestrator_enabled": orchestrator_enabled,
        "orchestrator_harnesses": orchestrator_harnesses,
        "orchestrator_endpoints": orchestrator_endpoints,
        "orchestrator_models": orchestrator_models,
        "orchestrator_running": orchestrator_running,
        "orchestrator": orch_summary,
    })
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

fn is_public_request(method: &Method, path: &str) -> bool {
    if method == Method::GET && matches!(path, "/" | "/health") {
        return true;
    }
    matches!(*method, Method::GET | Method::HEAD) && path.starts_with("/share/")
}

fn bearer_credential(value: &str) -> Option<&str> {
    let (scheme, credential) = value.trim().split_once(' ')?;
    let credential = credential.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !credential.is_empty()).then_some(credential)
}

/// Truthy values accepted for boolean environment flags (`1`/`true`/`yes`,
/// case-insensitive, surrounding whitespace ignored).
fn env_flag_is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// Read `RHM_STRICT_HEADER_AUTH` (set by the CLI from `--strict-header-auth`).
fn strict_header_auth_env_enabled() -> bool {
    std::env::var("RHM_STRICT_HEADER_AUTH")
        .ok()
        .is_some_and(|raw| env_flag_is_truthy(&raw))
}

/// Constant-time byte comparison for bearer/query tokens.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= *left ^ *right;
    }
    difference == 0
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        decoded.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        decoded.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query?.split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(raw_key) == key {
            return Some(percent_decode(raw_value));
        }
    }
    None
}

fn request_is_authorized(
    token: Option<&str>,
    no_auth: bool,
    headers: &HeaderMap,
    query: Option<&str>,
    strict_header_auth: bool,
) -> bool {
    if no_auth {
        return true;
    }
    let Some(expected) = token.filter(|token| !token.is_empty()) else {
        return true;
    };

    let header_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_credential);
    if header_token
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    {
        return true;
    }

    if !strict_header_auth
        && query_param(query, "token")
            .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    {
        return true;
    }

    false
}

fn is_web_api_route(path: &str) -> bool {
    path.starts_with("/api/web/")
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Decide whether the web session cookie must carry the `Secure` attribute.
///
/// The node terminates plain HTTP on loopback by default, but public tunnels
/// (Tailscale Funnel, Cloudflare Quick Tunnels) and HTTPS reverse proxies
/// front it with TLS. Trust the proxy's `x-forwarded-proto` hint or an
/// explicitly advertised `public_url` and only then mark the cookie `Secure`;
/// plain-HTTP localhost keeps working without it.
fn https_session_active(state: &AppState, headers: &HeaderMap) -> bool {
    let forwarded_proto_https = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("https")
        })
        .unwrap_or(false);
    if forwarded_proto_https {
        return true;
    }
    // An advertised https public URL only upgrades the cookie for proxied /
    // tunneled sessions. A browser talking to `http://127.0.0.1:<port>`
    // directly would drop a `Secure` cookie, so keep local plain-HTTP
    // sessions usable even when a tunnel URL is configured.
    let public_url_is_https = lock_public_url(&state.public_url)
        .as_deref()
        .is_some_and(|url| url.starts_with("https://"));
    public_url_is_https && !is_direct_loopback_request(headers)
}

fn set_session_cookie_header(
    session_id: &str,
    secure: bool,
) -> Result<HeaderValue, header::InvalidHeaderValue> {
    let mut cookie = format!(
        "{WEB_SESSION_COOKIE_NAME}={session_id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={WEB_SESSION_MAX_AGE_SECS}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie)
}

fn clear_session_cookie_header(secure: bool) -> HeaderValue {
    if secure {
        HeaderValue::from_static(
            "rhm_web_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure",
        )
    } else {
        HeaderValue::from_static("rhm_web_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    }
}

fn peer_addr_from_extensions(extensions: &Extensions) -> Option<SocketAddr> {
    extensions.get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0)
}

fn client_rate_limit_key(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> String {
    // SEC-A3: proxy headers are only trustworthy when the request actually
    // arrived over the loopback interface from a local tunnel/reverse-proxy.
    // A direct remote peer must never be able to pick its own rate-limit
    // bucket (and bypass lockout) by spoofing these headers.
    let peer_is_loopback = peer_addr
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false);
    if peer_is_loopback {
        // Tailscale Funnel connects from loopback and sets its own client-IP
        // header; prefer it so every external caller does not collapse into
        // the single `127.0.0.1` bucket.
        if state.trust_tailscale_headers {
            if let Some(ip) = first_header_token(headers, "x-rhm-client-ip") {
                return ip;
            }
        }
        if state.trust_cf_headers {
            if let Some(ip) = first_header_token(headers, "cf-connecting-ip") {
                return ip;
            }
        }
        if state.trust_tailscale_headers {
            if let Some(user) = first_header_token(headers, "tailscale-user-login") {
                return user;
            }
        }
    }
    if let Some(addr) = peer_addr {
        return addr.ip().to_string();
    }
    "direct".to_string()
}

fn unauthorized_bearer_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthorized",
            "message": "missing or invalid bearer token",
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn rate_limited_response(retry_after_secs: u64, two_factor_required: bool) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "ok": false,
            "error": "too many failed password attempts",
            "retry_after_secs": retry_after_secs,
            "two_factor_required": two_factor_required,
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, val);
    }
    response
}

fn two_factor_required_response(message: Option<&str>) -> Response {
    let error = message.unwrap_or("2FA password required");
    let body = json!({
        "ok": false,
        "error": error,
        "two_factor_required": true,
        "token_verified": true,
    });
    let mut response = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

#[allow(clippy::result_large_err)]
async fn verify_token_and_optional_2fa(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_addr: Option<SocketAddr>,
    enforce_2fa: bool,
) -> Result<(), Response> {
    if !enforce_2fa {
        if state.no_auth {
            return Ok(());
        }
        // SEC-A3: bearer guessing must be throttled even when there is no 2FA
        // password to verify. Without this branch an attacker could brute-force
        // the node token at full speed because only the 2FA path touched the
        // limiter.
        let rl_key = client_rate_limit_key(state, headers, peer_addr);
        if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
            return Err(rate_limited_response(retry_after, false));
        }
        return if request_is_authorized(
            state.token.as_deref(),
            state.no_auth,
            headers,
            query,
            state.strict_header_auth,
        ) {
            state.auth_rate_limiter.record_success(&rl_key);
            Ok(())
        } else {
            match state.auth_rate_limiter.record_failure(&rl_key) {
                Err(retry_after) => Err(rate_limited_response(retry_after, false)),
                Ok(()) => Err(unauthorized_bearer_response()),
            }
        };
    }

    // Enforce the auth rate limiter before touching the 2FA password store.
    // Otherwise an attacker could keep guessing 2FA codes without ever being
    // throttled (and successful/failed hashing would consume CPU unbounded).
    let rl_key = client_rate_limit_key(state, headers, peer_addr);
    if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
        return Err(rate_limited_response(retry_after, true));
    }

    let header_pass = headers
        .get("x-rhm-password")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|v| !v.is_empty());

    let mut combined_pass: Option<String> = None;
    let token_ok = if state.no_auth {
        true
    } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
        let mut matched = false;
        if let Some(provided) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(bearer_credential)
        {
            if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                matched = true;
            } else if let Some((tok_part, pass_part)) = provided.split_once(':') {
                if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                    matched = true;
                    if !pass_part.is_empty() {
                        combined_pass = Some(pass_part.to_string());
                    }
                }
            }
        }
        // Query-string authentication is disabled in strict header-only mode.
        if !matched && !state.strict_header_auth {
            if let Some(provided) = query_param(query, "token") {
                if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    matched = true;
                } else if let Some((tok_part, pass_part)) = provided.split_once(':') {
                    if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                        matched = true;
                        if !pass_part.is_empty() {
                            combined_pass = Some(pass_part.to_string());
                        }
                    }
                }
            }
        }
        matched
    } else {
        true
    };

    if !token_ok {
        // A bad bearer credential still consumes a rate-limit slot even when
        // 2FA is enabled, so token guessing cannot bypass the lockout.
        return match state.auth_rate_limiter.record_failure(&rl_key) {
            Err(retry_after) => Err(rate_limited_response(retry_after, true)),
            Ok(()) => Err(unauthorized_bearer_response()),
        };
    }

    // `?pass=` is intentionally unsupported: the 2FA password must travel in
    // the `X-Rhm-Password` header or the `Authorization: Bearer <token>:<pass>`
    // combined credential so it never appears in URLs, logs, or referrers.
    let password = header_pass.or(combined_pass);
    let Some(password) = password.filter(|p| !p.is_empty()) else {
        return Err(two_factor_required_response(None));
    };

    let verified = state.verify_two_factor_password(&password).await;
    if verified {
        state.auth_rate_limiter.record_success(&rl_key);
        Ok(())
    } else if let Err(retry_after) = state.auth_rate_limiter.record_failure(&rl_key) {
        Err(rate_limited_response(retry_after, true))
    } else {
        Err(two_factor_required_response(Some("invalid 2FA password")))
    }
}

async fn auth_middleware(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if request.method() == Method::OPTIONS
        || is_public_request(request.method(), path)
        || is_web_api_route(path)
    {
        return next.run(request).await;
    }

    let peer_addr = peer_addr_from_extensions(request.extensions());
    let enforce_2fa =
        state.password_store.is_enabled() && matches!(path, "/mcp" | "/sse" | "/messages");
    match verify_token_and_optional_2fa(
        &state,
        request.headers(),
        request.uri().query(),
        peer_addr,
        enforce_2fa,
    )
    .await
    {
        Ok(()) => next.run(request).await,
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// Sessions / SSE
// ---------------------------------------------------------------------------

fn new_session_id() -> String {
    Uuid::new_v4().to_string()
}

fn session_id_from(headers: &HeaderMap, params: &HashMap<String, String>) -> Option<String> {
    headers
        .get(MCP_SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| {
            params
                .get("session_id")
                .or_else(|| params.get("sessionId"))
                .map(String::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
}

fn next_session_generation() -> u64 {
    static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn prune_stale_sessions(sessions: &mut HashMap<String, SessionEntry>, now: Instant) {
    // Active streams are never pruned. Detached sessions get a short grace
    // period; sessions that never started streaming expire after the idle TTL.
    sessions.retain(|_, entry| {
        if entry.streaming {
            return true;
        }
        if let Some(detached_at) = entry.detached_at {
            return now.saturating_duration_since(detached_at) < SESSION_DETACH_GRACE;
        }
        now.saturating_duration_since(entry.last_seen) < SESSION_IDLE_TTL
    });
}

/// Evict the least-recently-seen non-streaming session. Returns false when
/// every remaining session is an active stream, which must never be pruned.
fn evict_oldest_idle_session(sessions: &mut HashMap<String, SessionEntry>) -> bool {
    let oldest = sessions
        .iter()
        .filter(|(_, entry)| !entry.streaming)
        .min_by_key(|(_, entry)| (entry.last_seen, entry.created_at))
        .map(|(id, _)| id.clone());
    match oldest {
        Some(id) => sessions.remove(&id).is_some(),
        None => false,
    }
}

/// Evict the oldest detached sessions once their count exceeds `max`.
///
/// This is the hard memory/channel bound for the grace period: even sustained
/// connection churn can never keep more than `max` detached sessions alive.
fn evict_excess_detached_sessions(sessions: &mut HashMap<String, SessionEntry>, max: usize) {
    let mut detached: Vec<(String, Instant)> = sessions
        .iter()
        .filter_map(|(id, entry)| {
            if entry.streaming {
                return None;
            }
            entry
                .detached_at
                .map(|detached_at| (id.clone(), detached_at))
        })
        .collect();
    if detached.len() <= max {
        return;
    }
    let excess = detached.len() - max;
    detached.sort_by_key(|(_, detached_at)| *detached_at);
    for (id, _) in detached.into_iter().take(excess) {
        sessions.remove(&id);
    }
}

/// Periodic maintenance: expire detached sessions past the grace period and
/// prune idle non-streaming registry entries.
fn reap_sessions(sessions: &Mutex<HashMap<String, SessionEntry>>, now: Instant) {
    let mut sessions = lock_sessions(sessions);
    prune_stale_sessions(&mut sessions, now);
    evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);
}

/// Lightweight periodic reaper so detached sessions (and their channels) never
/// leak when clients disappear without reconnecting.
async fn run_session_reaper(
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(SESSION_REAPER_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop_rx => break,
            _ = ticker.tick() => reap_sessions(&sessions, Instant::now()),
        }
    }
}

/// Create a session (or reuse an existing server-issued one) for `initialize`.
///
/// A client-supplied `Mcp-Session-Id` is only honored when the server already
/// knows it. Any other value is discarded and replaced with a fresh UUID v4 so
/// callers cannot fixate or guess a brand-new session id.
fn ensure_session(state: &AppState, preferred: Option<String>) -> String {
    let mut sessions = lock_sessions(&state.sessions);
    let now = Instant::now();

    prune_stale_sessions(&mut sessions, now);

    if let Some((id, entry)) = preferred
        .as_deref()
        .and_then(|id| sessions.get_mut(id).map(|entry| (id.to_string(), entry)))
    {
        entry.last_seen = now;
        return id;
    }

    while sessions.len() >= MAX_SESSIONS && evict_oldest_idle_session(&mut sessions) {}
    evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);

    let id = loop {
        let candidate = new_session_id();
        if !sessions.contains_key(&candidate) {
            break candidate;
        }
    };

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    sessions.insert(
        id.clone(),
        SessionEntry {
            tx,
            rx: Some(rx),
            streaming: false,
            created_at: now,
            last_seen: now,
            generation: next_session_generation(),
            detached_at: None,
        },
    );
    id
}

#[allow(clippy::type_complexity)]
fn attach_sse(
    state: &AppState,
    preferred: Option<String>,
) -> Result<
    (
        String,
        mpsc::Sender<SsePayload>,
        mpsc::Receiver<SsePayload>,
        SessionGuard,
    ),
    StatusCode,
> {
    if let Some(id) = preferred.filter(|id| !id.is_empty()) {
        let now = Instant::now();
        let (tx, rx, generation) = {
            let mut sessions = lock_sessions(&state.sessions);
            prune_stale_sessions(&mut sessions, now);
            let Some(entry) = sessions.get_mut(&id) else {
                return Err(StatusCode::NOT_FOUND);
            };

            if entry.streaming {
                // Soft reconnect: supersede the (possibly half-open) stream by
                // bumping the generation and replacing the channel. Dropping
                // the old sender closes the old receiver cleanly, terminating
                // the superseded stream whose stale guard becomes a no-op.
                let generation = next_session_generation();
                let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                entry.tx = new_tx;
                entry.rx = None;
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                entry.generation = generation;
                (entry.tx.clone(), new_rx, generation)
            } else {
                // Fresh, detached-within-grace, or previously initialized
                // session: reuse its channel when available. Every stream
                // incarnation gets a unique generation so a guard from a
                // superseded incarnation can never detach this one.
                let generation = next_session_generation();
                entry.generation = generation;
                let rx = match entry.rx.take() {
                    Some(rx) => rx,
                    None => {
                        let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                        entry.tx = new_tx;
                        new_rx
                    }
                };
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                (entry.tx.clone(), rx, generation)
            }
        };
        let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
        return Ok((id, tx, rx, guard));
    }

    let id = new_session_id();
    let now = Instant::now();
    let generation = next_session_generation();
    let (tx, rx) = {
        let mut sessions = lock_sessions(&state.sessions);
        prune_stale_sessions(&mut sessions, now);
        while sessions.len() >= MAX_SESSIONS && evict_oldest_idle_session(&mut sessions) {}
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
        sessions.insert(
            id.clone(),
            SessionEntry {
                tx: tx.clone(),
                rx: None,
                streaming: true,
                created_at: now,
                last_seen: now,
                generation,
                detached_at: None,
            },
        );
        (tx, rx)
    };

    let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
    Ok((id, tx, rx, guard))
}

fn payload_to_event(payload: SsePayload) -> Event {
    let event = Event::default().data(payload.data);
    match payload.event {
        Some(name) => event.event(name),
        None => event,
    }
}

fn sse_stream(
    rx: mpsc::Receiver<SsePayload>,
    session_guard: SessionGuard,
    stream_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    stream::unfold(
        (rx, session_guard, stream_guard),
        |(mut rx, session_guard, stream_guard)| async move {
            match rx.recv().await {
                Some(payload) => {
                    let event = Ok::<Event, Infallible>(payload_to_event(payload));
                    Some((event, (rx, session_guard, stream_guard)))
                }
                None => None,
            }
        },
    )
}

fn sse_response(state: &AppState, endpoint_path: &str, preferred: Option<String>) -> Response {
    let Some(stream_guard) = SseStreamGuard::acquire(Arc::clone(&state.active_sse_streams)) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too many active SSE streams" })),
        )
            .into_response();
    };

    match attach_sse(state, preferred) {
        Ok((id, tx, rx, session_guard)) => {
            let endpoint = format!("{endpoint_path}?session_id={id}");
            let _ = tx.try_send(SsePayload {
                event: Some("endpoint"),
                data: endpoint,
            });
            let stream = sse_stream(rx, session_guard, stream_guard);
            Sse::new(stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response()
        }
        Err(status) => {
            let message = if status == StatusCode::NOT_FOUND {
                "unknown MCP session"
            } else if status == StatusCode::CONFLICT {
                "MCP session is already streaming"
            } else {
                "cannot open event stream"
            };
            (status, Json(json!({ "error": message }))).into_response()
        }
    }
}

async fn sse_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response(&state, &headers, &params, true);
    }
    sse_response(&state, "/messages", session_id_from(&headers, &params))
}

fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.to_ascii_lowercase().contains("text/event-stream"))
}

async fn sse_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response(&state, &headers, &params, true);
    }
    if accepts_event_stream(&headers) {
        sse_response(&state, "/mcp", session_id_from(&headers, &params))
    } else {
        Json(health_payload(&state)).into_response()
    }
}

async fn delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(id) = session_id_from(&headers, &params) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing Mcp-Session-Id header" })),
        )
            .into_response();
    };

    let removed = lock_sessions(&state.sessions).remove(&id).is_some();
    if removed {
        (
            StatusCode::OK,
            Json(json!({ "ok": true, "closed": true, "session_id": id })),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session", "session_id": id })),
        )
            .into_response()
    }
}

fn forward_to_session(state: &AppState, session_id: &str, body: &str) {
    let sender = lock_sessions(&state.sessions)
        .get(session_id)
        .filter(|entry| entry.streaming)
        .map(|entry| entry.tx.clone());
    if let Some(sender) = sender {
        let _ = sender.try_send(SsePayload {
            event: None,
            data: body.to_string(),
        });
    }
}

/// Whether `session_id` names a registry entry with a live SSE stream attached.
fn session_is_streaming(sessions: &Mutex<HashMap<String, SessionEntry>>, session_id: &str) -> bool {
    lock_sessions(sessions)
        .get(session_id)
        .is_some_and(|entry| entry.streaming)
}

// ---------------------------------------------------------------------------
// JSON-RPC / MCP
// ---------------------------------------------------------------------------

struct RpcOutcome {
    response: Option<JsonRpcResponse>,
    session_id: Option<String>,
}

/// Build the arguments for a remote MCP `tools/call`.
///
/// The transport is the trust boundary: `_origin` is always overwritten with
/// `"mcp"` so an HTTP caller can never impersonate a local operator and lift
/// the restrictions enforced by `node_control`.
fn remote_tool_arguments(params: &Value) -> Value {
    let mut arguments = match params.get("arguments") {
        Some(Value::Object(object)) => Value::Object(object.clone()),
        _ => json!({}),
    };
    if let Some(object) = arguments.as_object_mut() {
        object.insert("_origin".to_string(), json!("mcp"));
    }
    arguments
}

fn cached_tools_list_payload() -> Value {
    static CACHED_TOOLS_LIST: std::sync::OnceLock<Mutex<Option<(u64, Value)>>> =
        std::sync::OnceLock::new();
    let cache = CACHED_TOOLS_LIST.get_or_init(|| Mutex::new(None));
    let rev = rhm_core::orchestrator::state_revision();
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_rev, ref payload)) = *guard {
        if cached_rev == rev {
            return payload.clone();
        }
    }
    let payload = json!({ "tools": tools::list_tools() });
    *guard = Some((rev, payload.clone()));
    payload
}

#[allow(clippy::too_many_arguments)]
fn finish_tool_call(
    state: &AppState,
    id: Option<Value>,
    call_id: u64,
    name: &str,
    args_summary: String,
    args_full: String,
    started: Instant,
    result: Result<Value, String>,
) -> JsonRpcResponse {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (ok, result_summary) = summarize_tool_result(name, &result);
    let result_full = format_tool_result_full(&result);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    {
        let mut logs = lock_recent_logs(&state.recent_logs);
        while logs.len() >= MAX_RECENT_LOGS {
            logs.pop_front();
        }
        logs.push_back(json!({
            "call_id": call_id,
            "tool": name,
            "args_summary": redact_secret_patterns(&args_summary),
            "args_full": args_full,
            "result_summary": redact_secret_patterns(&result_summary),
            "result_full": result_full,
            "ok": ok,
            "elapsed_ms": elapsed_ms,
            "ts_ms": ts_ms,
        }));
    }
    tracing::info!(
        call_id,
        tool = %name,
        args = %args_summary,
        ok,
        elapsed_ms,
        result = %result_summary,
        "mcp tools/call"
    );
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCall {
                call_id,
                tool: name.to_string(),
                args_summary,
                args_full,
                result_summary,
                result_full,
                ok,
                elapsed_ms,
            },
        );
    }
    JsonRpcResponse::ok(id, mcp_call_tool_result_for(name, result))
}

fn dispatch_rpc(
    state: &AppState,
    request: JsonRpcRequest,
    requested_session: Option<String>,
) -> RpcOutcome {
    let JsonRpcRequest {
        id, method, params, ..
    } = request;

    // JSON-RPC notifications (including MCP `notifications/initialized`) never
    // carry a response body.
    if id.is_none() || method.starts_with("notifications/") {
        return RpcOutcome {
            response: None,
            session_id: None,
        };
    }

    let mut session_id = None;
    let response = match method.as_str() {
        "initialize" => {
            let session = ensure_session(state, requested_session);
            let policy = lock_policy(&state.policy).clone();
            let server_name = policy.server_name.clone();
            let instructions = rhm_core::orchestrator::build_initialize_instructions(&policy);
            session_id = Some(session);
            let mut result = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": {
                    "name": server_name,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            });
            if let (Some(instructions), Some(obj)) = (instructions, result.as_object_mut()) {
                obj.insert("instructions".to_string(), Value::String(instructions));
            }
            JsonRpcResponse::ok(id, result)
        }
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, cached_tools_list_payload()),
        "tools/call" => {
            state.tool_calls.fetch_add(1, Ordering::Relaxed);
            let call_id = next_tool_call_id();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = remote_tool_arguments(&params);
            let args_summary = summarize_tool_args(&arguments);
            let args_full = format_tool_args_full(&arguments);
            // Avoid cloning the (potentially large) argument snapshots when no
            // event callback is registered.
            if state.on_event.is_some() {
                emit_event(
                    state.on_event.as_ref(),
                    NodeEvent::ToolCallStarted {
                        call_id,
                        tool: name.to_string(),
                        args_summary: args_summary.clone(),
                        args_full: args_full.clone(),
                    },
                );
            }
            let started = Instant::now();
            let result = tools::call_tool_with_policy_lock(state.policy.as_ref(), name, &arguments);
            finish_tool_call(
                state,
                id,
                call_id,
                name,
                args_summary,
                args_full,
                started,
                result,
            )
        }
        other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}")),
    };

    RpcOutcome {
        response: Some(response),
        session_id,
    }
}

// ---------------------------------------------------------------------------
// MCP progress notifications for blocking `orchestrator_jobs` waits
// ---------------------------------------------------------------------------

/// The runs an `orchestrator_jobs` wait action blocks on: either explicit
/// run/job ids, or every run in a batch.
#[derive(Debug, Clone)]
struct OrchestratorWaitTarget {
    /// Explicit `run_id` / `job_ids` entries. Empty when the wait targets a
    /// whole batch (or the arguments are malformed, in which case the tool
    /// call itself fails immediately and no heartbeat is ever emitted).
    run_ids: Vec<String>,
    /// Batch filter used when the caller passed `batch_id`.
    batch_id: Option<String>,
}

/// Everything the heartbeat task needs to emit progress for one `tools/call`.
#[derive(Debug, Clone)]
struct WaitProgressPlan {
    progress_token: Value,
    session_id: String,
    action: String,
    target: OrchestratorWaitTarget,
}

/// Extract `_meta.progressToken` from a `tools/call` request.
///
/// Per the MCP spec the token is either a string or a number; anything else is
/// treated as absent so a malformed request can never opt itself into
/// progress reporting.
fn extract_progress_token(params: &Value) -> Option<Value> {
    let token = params.get("_meta")?.get("progressToken")?;
    match token {
        Value::String(_) | Value::Number(_) => Some(token.clone()),
        _ => None,
    }
}

/// `orchestrator_jobs` actions that block on remote runs. These (and only
/// these) earn a `notifications/progress` heartbeat.
fn is_orchestrator_wait_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "wait" | "wait_all" | "wait_any"
    )
}

/// Mirror how `orchestrator_jobs` resolves its wait target, so heartbeat
/// status lines describe exactly the runs the tool is blocking on.
fn orchestrator_wait_target(arguments: &Value) -> OrchestratorWaitTarget {
    let batch_id = arguments
        .get("batch_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);

    let mut run_ids: Vec<String> = arguments
        .get("job_ids")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if run_ids.is_empty() {
        if let Some(run_id) = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            run_ids.push(run_id.to_string());
        }
    }

    OrchestratorWaitTarget { run_ids, batch_id }
}

/// Decide whether a `tools/call` should emit periodic `notifications/progress`
/// frames while it blocks.
///
/// A plan is produced only when ALL of the following hold, keeping every
/// other request on the exact pre-progress code path:
/// * the tool is `orchestrator_jobs` with a `wait` / `wait_all` / `wait_any`
///   action,
/// * the request carries `_meta.progressToken` (string or number), and
/// * the caller attached a session id backed by a live SSE stream.
fn plan_wait_progress(
    state: &AppState,
    tool: &str,
    params: &Value,
    requested_session: Option<&str>,
) -> Option<WaitProgressPlan> {
    if tool != "orchestrator_jobs" {
        return None;
    }
    let empty = Value::Null;
    let arguments = params.get("arguments").unwrap_or(&empty);
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !is_orchestrator_wait_action(&action) {
        return None;
    }
    let progress_token = extract_progress_token(params)?;
    let session_id = requested_session?.to_string();
    // Without a live SSE stream there is nowhere to deliver progress frames;
    // fall back to the exact pre-progress behavior.
    if !session_is_streaming(&state.sessions, &session_id) {
        return None;
    }
    Some(WaitProgressPlan {
        progress_token,
        session_id,
        action,
        target: orchestrator_wait_target(arguments),
    })
}

/// Build one MCP `notifications/progress` frame (a JSON-RPC 2.0 notification).
fn build_progress_notification(progress_token: &Value, progress: u64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": progress_token,
            "progress": progress,
            "message": message,
        }
    })
}

/// Best-effort delivery of one heartbeat frame to the caller's SSE session.
///
/// Missing sessions, detached (non-streaming) entries and closed channels are
/// silent no-ops: a progress heartbeat must never fail the tool call it
/// decorates.
fn send_progress_notification(
    state: &AppState,
    session_id: &str,
    progress_token: &Value,
    progress: u64,
    message: &str,
) {
    let notification = build_progress_notification(progress_token, progress, message);
    let Ok(body) = serde_json::to_string(&notification) else {
        return;
    };
    forward_to_session(state, session_id, &body);
}

/// Live one-line status of the runs a wait is blocking on, for the heartbeat
/// `message` field.
///
/// Reads the orchestrator through the read-only `list_runs` snapshot, which
/// never mutates state and holds no lock across the wait, so a heartbeat can
/// neither perturb nor deadlock with the wait it reports on. Returns `None`
/// when nothing about the target is currently known.
fn wait_progress_status_summary(target: &OrchestratorWaitTarget) -> Option<String> {
    let snapshots =
        rhm_core::orchestrator::list_runs(WAIT_PROGRESS_RUN_LIMIT, target.batch_id.as_deref());
    let relevant: Vec<_> = snapshots
        .into_iter()
        .filter(|snap| {
            target.run_ids.is_empty()
                || target
                    .run_ids
                    .iter()
                    .any(|id| id.as_str() == snap.run_id.as_str())
        })
        .collect();
    if relevant.is_empty() {
        return None;
    }
    if relevant.len() == 1 {
        let single = &relevant[0];
        return Some(format!(
            "run {}: {}",
            single.run_id,
            single.agent_state.as_str()
        ));
    }
    let active = relevant
        .iter()
        .filter(|snap| matches!(snap.agent_state, AgentState::Queued | AgentState::Working))
        .count();
    let done = relevant
        .iter()
        .filter(|snap| matches!(snap.agent_state, AgentState::Done | AgentState::Idle))
        .count();
    let failed = relevant
        .iter()
        .filter(|snap| snap.agent_state == AgentState::Failed)
        .count();
    let mut summary = format!("{active} active, {done} done, {failed} failed");
    let blocked = relevant
        .iter()
        .filter(|snap| snap.agent_state == AgentState::Blocked)
        .count();
    if blocked > 0 {
        summary.push_str(&format!(", {blocked} blocked"));
    }
    Some(summary)
}

/// Assemble the heartbeat `message` line: what we are waiting on, for how
/// long, and where the runs stand right now.
fn wait_progress_message(
    action: &str,
    elapsed_secs: u64,
    target: &OrchestratorWaitTarget,
) -> String {
    let mut message = format!("orchestrator_jobs waiting ({action}, {elapsed_secs}s elapsed");
    if let Some(status) = wait_progress_status_summary(target) {
        message.push_str(", ");
        message.push_str(&status);
    }
    message.push(')');
    message
}

/// Spawn the heartbeat task for one blocking wait.
///
/// The task wakes every `interval`, builds a `notifications/progress` frame
/// carrying the elapsed seconds and a live status line, and pushes it to the
/// caller's session through the same forwarder as the eventual tool result. It
/// loops until [`WaitProgressGuard`] aborts it when the decorated `tools/call`
/// finishes. Sending is best-effort: a missing session or a closed channel
/// simply drops that frame.
fn spawn_wait_progress_heartbeat(
    state: &AppState,
    plan: WaitProgressPlan,
    started: Instant,
    interval: Duration,
) -> JoinHandle<()> {
    // Cheap: every `AppState` field is an Arc (or a small scalar), so the
    // heartbeat shares the exact session registry and delivery path of the
    // request it decorates instead of holding a borrowed reference to it.
    let state = state.clone();
    tokio::spawn(async move {
        let WaitProgressPlan {
            progress_token,
            session_id,
            action,
            target,
        } = plan;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A fresh tokio interval fires immediately; consume that opening tick
        // so the first heartbeat lands a full interval into the wait instead
        // of announcing "0s elapsed" before anything has happened.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let elapsed_secs = started.elapsed().as_secs();
            let message = wait_progress_message(&action, elapsed_secs, &target);
            send_progress_notification(
                &state,
                &session_id,
                &progress_token,
                elapsed_secs,
                &message,
            );
        }
    })
}

/// Aborts a wait heartbeat the moment the `tools/call` it decorates returns,
/// so no progress frame can ever reach the session after the tool result.
struct WaitProgressGuard(Option<JoinHandle<()>>);

impl WaitProgressGuard {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }
}

impl Drop for WaitProgressGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn dispatch_rpc_async(
    state: &AppState,
    request: JsonRpcRequest,
    requested_session: Option<String>,
) -> RpcOutcome {
    // Every request-bearing `tools/call` is offloaded: tools such as
    // `bash_exec`, `grep_search`, `fs_index` and `glob_find` block for a long
    // time and must never occupy a Tokio async worker thread.
    let is_tool_call = request.id.is_some() && request.method == "tools/call";

    if !is_tool_call {
        return dispatch_rpc(state, request, requested_session);
    }

    let JsonRpcRequest { id, params, .. } = request;
    state.tool_calls.fetch_add(1, Ordering::Relaxed);
    let call_id = next_tool_call_id();
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arguments = remote_tool_arguments(&params);
    let args_summary = summarize_tool_args(&arguments);
    let args_full = format_tool_args_full(&arguments);
    // Only clone the argument snapshots when an event callback will consume
    // them; the no-callback path keeps ownership for `finish_tool_call`.
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCallStarted {
                call_id,
                tool: name.clone(),
                args_summary: args_summary.clone(),
                args_full: args_full.clone(),
            },
        );
    }
    let started = Instant::now();
    let rev_before = rhm_core::orchestrator::state_revision();
    let policy = Arc::clone(&state.policy);
    let name_for_task = name.clone();
    // MCP progress reporting: only an `orchestrator_jobs` wait that carries a
    // `_meta.progressToken` and is attached to a live SSE session earns a
    // heartbeat; every other request takes the exact pre-progress path.
    let wait_progress =
        plan_wait_progress(state, &name_for_task, &params, requested_session.as_deref()).map(
            |plan| {
                WaitProgressGuard::new(spawn_wait_progress_heartbeat(
                    state,
                    plan,
                    started,
                    WAIT_PROGRESS_INTERVAL,
                ))
            },
        );
    let result = if name_for_task == "orchestrator_jobs" {
        tools::call_orchestrator_jobs_async(policy.as_ref(), &arguments).await
    } else if name_for_task == "orchestrator_dispatch" {
        tools::call_orchestrator_dispatch_async(policy.as_ref(), &arguments).await
    } else {
        tokio::task::spawn_blocking(move || {
            tools::call_tool_with_policy_lock(policy.as_ref(), &name_for_task, &arguments)
        })
        .await
        .unwrap_or_else(|err| Err(format!("tool task failed: {err}")))
    };
    // The blocking wait (if any) is over: stop the heartbeat before building
    // the response so no progress frame lands on the session after the result.
    drop(wait_progress);
    if rhm_core::orchestrator::state_revision() != rev_before {
        state.notify_tools_list_changed();
    }

    RpcOutcome {
        response: Some(finish_tool_call(
            state,
            id,
            call_id,
            &name,
            args_summary,
            args_full,
            started,
            result,
        )),
        session_id: None,
    }
}

/// Aborts the spawned RPC task if the HTTP client drops the Streamable HTTP SSE
/// response stream before completion.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Upgrade an async JSON-RPC execution to a Streamable HTTP SSE response
/// (`Content-Type: text/event-stream`), emitting `: keep-alive\n\n` every
/// `keep_alive_interval` while awaiting completion, then delivering the
/// JSON-RPC response as `event: message\ndata: <json>\n\n` and closing cleanly.
fn streamable_rpc_sse_response<F>(
    request_id: Option<Value>,
    requested_session: Option<&str>,
    keep_alive_interval: Duration,
    rpc_future: F,
) -> Response
where
    F: std::future::Future<Output = Option<String>> + Send + 'static,
{
    let handle = tokio::spawn(rpc_future);
    let start = tokio::time::Instant::now() + keep_alive_interval;
    let mut ticker = tokio::time::interval_at(start, keep_alive_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let stream = stream::unfold(
        Some((AbortOnDrop(Some(handle)), ticker, request_id)),
        |state| async move {
            let (mut handle_guard, mut ticker, request_id) = state?;
            let handle = handle_guard.0.as_mut()?;
            tokio::select! {
                biased;
                res = handle => {
                    handle_guard.0 = None;
                    let body = match res {
                        Ok(Some(body)) => body,
                        Ok(None) => return None,
                        Err(err) => {
                            let err_resp = JsonRpcResponse::err(
                                request_id,
                                -32603,
                                format!("tool task failed: {err}"),
                            );
                            serde_json::to_string(&err_resp).ok()?
                        }
                    };
                    let frame = format!("event: message\ndata: {body}\n\n");
                    Some((Ok::<Vec<u8>, Infallible>(frame.into_bytes()), None))
                }
                _ = ticker.tick() => {
                    Some((
                        Ok::<Vec<u8>, Infallible>(b": keep-alive\n\n".to_vec()),
                        Some((handle_guard, ticker, request_id)),
                    ))
                }
            }
        },
    );

    let mut http_response = (StatusCode::OK, Body::from_stream(stream)).into_response();
    let headers = http_response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Some(session_id) = requested_session {
        if let Ok(value) = HeaderValue::from_str(session_id) {
            headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), value);
        }
    }
    http_response
}

async fn mcp_rpc(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(request): Json<JsonRpcRequest>,
) -> Response {
    let requested_session = session_id_from(&headers, &params);
    let upgrade_to_sse =
        request.id.is_some() && request.method == "tools/call" && accepts_event_stream(&headers);
    if upgrade_to_sse {
        let request_id = request.id.clone();
        let state_for_task = state.clone();
        let session_for_task = requested_session.clone();
        return streamable_rpc_sse_response(
            request_id,
            requested_session.as_deref(),
            STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL,
            async move {
                let outcome =
                    dispatch_rpc_async(&state_for_task, request, session_for_task.clone()).await;
                let response = outcome.response?;
                let body = match serde_json::to_string(&response) {
                    Ok(body) => body,
                    Err(err) => {
                        let fallback = JsonRpcResponse::err(
                            response.id,
                            -32603,
                            format!("failed to serialize MCP response: {err}"),
                        );
                        serde_json::to_string(&fallback).ok()?
                    }
                };
                if let Some(session_id) = session_for_task.as_deref() {
                    forward_to_session(&state_for_task, session_id, &body);
                }
                Some(body)
            },
        );
    }

    let outcome = dispatch_rpc_async(&state, request, requested_session.clone()).await;

    let Some(response) = outcome.response else {
        return StatusCode::ACCEPTED.into_response();
    };

    // Serialize exactly once: the same body feeds the SSE forwarder and the
    // HTTP response, instead of serializing via `to_string` and then again via
    // `Json(response)`.
    let body = match serde_json::to_string(&response) {
        Ok(body) => body,
        // Serialization of our own response type cannot realistically fail;
        // fall back to axum's Json so the error semantics stay unchanged.
        Err(_) => return Json(response).into_response(),
    };

    if let Some(session_id) = requested_session.as_deref() {
        forward_to_session(&state, session_id, &body);
    }

    let mut http_response = (StatusCode::OK, body).into_response();
    http_response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let session_header = outcome
        .session_id
        .and_then(|session_id| HeaderValue::from_str(session_id.as_str()).ok());
    if let Some(value) = session_header {
        http_response
            .headers_mut()
            .insert(HeaderName::from_static(MCP_SESSION_HEADER), value);
    }
    http_response
}

/// Wrap a tool result in the MCP `CallToolResult` envelope.
///
/// Tool implementations return raw structured JSON; the transport is the single
/// place that turns it into the spec-mandated content block. A tool-level
/// `{"error": ...}` value (or a dispatch error) marks the result as `isError`.
///
/// v0.7.6 parity: `job_output` reports killed jobs and non-zero exit codes as
/// ordinary fields (`status` / `exit_code`) in a successful result, so those
/// results must never be promoted to `isError: true` by the transport.
fn truncate_for_log(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = clean.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}…")
    }
}

fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("secret")
        || lower.contains("auth_key")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("authorization")
        || lower.contains("bearer")
        || lower.contains("extra_headers")
        || lower.contains("private_key")
        || lower.contains("credentials")
        || lower.contains("cookie")
}

/// Prefixes of well-known credential formats that can appear inside free-form
/// text (command output, error messages, log lines).
const SECRET_PREFIXES: &[&str] = &["sk-", "ghp_", "oc_", "glpat-", "xoxb-"];

/// Mask credential-shaped tokens embedded in arbitrary text.
///
/// A prefix only counts at a token boundary (start of string or after a
/// non-alphanumeric character) and only when at least 12 token characters
/// follow it. Matching is done on char boundaries so multi-byte UTF-8 text is
/// preserved intact.
fn redact_secret_patterns(s: &str) -> String {
    if SECRET_PREFIXES.iter().all(|prefix| !s.contains(prefix)) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut copied_until = 0usize;
    let mut idx = 0usize;
    let mut prev: Option<char> = None;

    while idx < s.len() {
        let ch = s[idx..].chars().next().expect("index is a char boundary");
        let at_boundary = prev.is_none_or(|prev| !prev.is_ascii_alphanumeric());
        let mut matched = None;

        if at_boundary {
            for prefix in SECRET_PREFIXES {
                if !s[idx..].starts_with(prefix) {
                    continue;
                }
                let token_start = idx + prefix.len();
                let token_len: usize = s[token_start..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    .map(char::len_utf8)
                    .sum();
                if token_len >= 12 {
                    matched = Some((*prefix, token_start + token_len));
                    break;
                }
            }
        }

        if let Some((prefix, token_end)) = matched {
            out.push_str(&s[copied_until..idx]);
            out.push_str(prefix);
            out.push_str("...[REDACTED]");
            copied_until = token_end;
            idx = token_end;
            prev = s[..idx].chars().next_back();
            continue;
        }

        idx += ch.len_utf8();
        prev = Some(ch);
    }

    out.push_str(&s[copied_until..]);
    out
}

const MAX_FULL_LOG_CHARS: usize = 16_000;
const REDACT_BOUNDARY_SLACK_CHARS: usize = 128;

fn slice_prefix_chars(s: &str, max_chars: usize) -> (&str, bool) {
    if s.len() <= max_chars {
        return (s, false);
    }
    match s.char_indices().nth(max_chars) {
        None => (s, false),
        Some((byte_idx, _)) => (&s[..byte_idx], true),
    }
}

fn redact_sensitive_json_capped(val: &Value, remaining: &mut usize, truncated: &mut bool) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len().min(64));
            for (k, v) in map {
                if *remaining == 0 {
                    *truncated = true;
                    break;
                }
                *remaining = remaining.saturating_sub(k.len().min(64) + 4);
                if is_sensitive_arg_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(
                        k.clone(),
                        redact_sensitive_json_capped(v, remaining, truncated),
                    );
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len().min(64));
            for item in arr {
                if *remaining == 0 {
                    *truncated = true;
                    break;
                }
                *remaining = remaining.saturating_sub(2);
                out.push(redact_sensitive_json_capped(item, remaining, truncated));
            }
            Value::Array(out)
        }
        Value::String(s) => {
            if *remaining == 0 {
                *truncated = true;
                return Value::String(String::new());
            }
            let scan_limit = remaining.saturating_add(REDACT_BOUNDARY_SLACK_CHARS);
            let (prefix, cut) = slice_prefix_chars(s, scan_limit);
            let redacted = redact_secret_patterns(prefix);
            let consumed = if cut {
                *truncated = true;
                *remaining
            } else {
                redacted.len().min(*remaining)
            };
            *remaining = remaining.saturating_sub(consumed);
            Value::String(redacted)
        }
        other => {
            *remaining = remaining.saturating_sub(4);
            other.clone()
        }
    }
}

#[cfg(test)]
fn redact_sensitive_json(val: &Value) -> Value {
    let mut remaining = usize::MAX;
    let mut truncated = false;
    redact_sensitive_json_capped(val, &mut remaining, &mut truncated)
}

fn cap_full_log_text(raw: String, force_truncated: bool) -> String {
    if raw.len() <= MAX_FULL_LOG_CHARS {
        return if force_truncated {
            format!("{raw}\n[...truncated at 16KB]")
        } else {
            raw
        };
    }
    match raw.char_indices().nth(MAX_FULL_LOG_CHARS) {
        None => {
            if force_truncated {
                format!("{raw}\n[...truncated at 16KB]")
            } else {
                raw
            }
        }
        Some((byte_idx, _)) => format!("{}\n[...truncated at 16KB]", &raw[..byte_idx]),
    }
}

fn format_tool_args_full(args: &Value) -> String {
    match args {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        _ => {
            let mut remaining = MAX_FULL_LOG_CHARS;
            let mut truncated = false;
            let redacted = redact_sensitive_json_capped(args, &mut remaining, &mut truncated);
            let formatted =
                serde_json::to_string_pretty(&redacted).unwrap_or_else(|_| redacted.to_string());
            cap_full_log_text(formatted, truncated)
        }
    }
}

fn format_tool_result_full(result: &Result<Value, String>) -> String {
    match result {
        Err(e) => {
            let (prefix, cut) =
                slice_prefix_chars(e, MAX_FULL_LOG_CHARS + REDACT_BOUNDARY_SLACK_CHARS);
            cap_full_log_text(redact_secret_patterns(prefix), cut)
        }
        Ok(v) => {
            let mut remaining = MAX_FULL_LOG_CHARS;
            let mut truncated = false;
            let redacted = redact_sensitive_json_capped(v, &mut remaining, &mut truncated);
            let formatted =
                serde_json::to_string_pretty(&redacted).unwrap_or_else(|_| redacted.to_string());
            cap_full_log_text(formatted, truncated)
        }
    }
}

fn format_log_value(val: &Value, max_chars: usize) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("\"{}\"", truncate_for_log(s, max_chars)),
        Value::Array(arr) => format!("[{} items]", arr.len()),
        Value::Object(map) => format!("{{{} keys}}", map.len()),
    }
}

fn summarize_tool_args(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return String::new();
    };
    const PRIORITY_KEYS: &[&str] = &[
        "action",
        "section",
        "path",
        "paths",
        "command",
        "pattern",
        "query",
        "url",
        "name",
        "id",
        "job_id",
        "run_id",
        "lease_id",
        "target_id",
        "harness",
        "endpoint",
        "model",
        "number",
        "stream",
        "on",
        "value",
        "mode",
        "dry_run",
        "ops",
    ];
    let mut parts: Vec<String> = Vec::new();
    for key in PRIORITY_KEYS {
        if let Some(val) = map.get(*key) {
            if *key == "ops" {
                if let Some(arr) = val.as_array() {
                    let op_paths: Vec<String> = arr
                        .iter()
                        .take(3)
                        .map(|item| {
                            let op_name = item
                                .get("tool")
                                .or_else(|| item.get("op"))
                                .and_then(Value::as_str)
                                .unwrap_or("op");
                            let p = item
                                .get("path")
                                .or_else(|| item.get("args").and_then(|a| a.get("path")))
                                .and_then(Value::as_str);
                            match p {
                                Some(path) => format!("{op_name}:{}", truncate_for_log(path, 36)),
                                None => op_name.to_string(),
                            }
                        })
                        .collect();
                    let suffix = if arr.len() > 3 { ", …" } else { "" };
                    parts.push(format!(
                        "ops={} [{}{suffix}]",
                        arr.len(),
                        op_paths.join(", ")
                    ));
                }
            } else if *key == "paths" {
                if let Some(arr) = val.as_array() {
                    let preview: Vec<String> = arr
                        .iter()
                        .take(2)
                        .filter_map(Value::as_str)
                        .map(|s| truncate_for_log(s, 36))
                        .collect();
                    parts.push(format!("paths={} [{}]", arr.len(), preview.join(", ")));
                }
            } else {
                parts.push(format!("{key}={}", format_log_value(val, 64)));
            }
        }
    }
    if let Some(content) = map.get("content").and_then(Value::as_str) {
        parts.push(format!("content={}B", content.len()));
    }
    if let Some(text) = map.get("text").and_then(Value::as_str) {
        parts.push(format!("text=\"{}\"", truncate_for_log(text, 48)));
    }
    if map.contains_key("old_string") || map.contains_key("new_string") {
        let old_len = map
            .get("old_string")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        let new_len = map
            .get("new_string")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        parts.push(format!("diff={old_len}B->{new_len}B"));
    }
    if parts.is_empty() {
        for (k, v) in map {
            if k.starts_with('_') || is_sensitive_arg_key(k) {
                continue;
            }
            parts.push(format!("{k}={}", format_log_value(v, 48)));
            if parts.len() >= 4 {
                break;
            }
        }
    }
    truncate_for_log(&parts.join(", "), 220)
}

fn is_structured_job_payload(tool_name: &str, value: &Value) -> bool {
    (tool_name == "job_output" || tool_name == "orchestrator_jobs")
        && (value.get("status").is_some()
            || value.get("run").is_some()
            || value.get("runs").is_some()
            || value.get("jobs").is_some())
}

fn summarize_tool_result(tool_name: &str, result: &Result<Value, String>) -> (bool, String) {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_job_output = is_structured_job_payload(tool_name, value);
            let is_error = (value.get("error").is_some() && !is_job_output)
                || value.get("ok").and_then(Value::as_bool) == Some(false);
            (value, is_error)
        }
        Err(message) => return (false, format!("error: {}", truncate_for_log(message, 160))),
    };

    if let Some(arr) = value.as_array() {
        return (!is_error, format!("{} item(s)", arr.len()));
    }
    let Some(map) = value.as_object() else {
        return (!is_error, format_log_value(value, 140));
    };

    if let Some(err) = map.get("error").and_then(Value::as_str) {
        return (false, format!("error: {}", truncate_for_log(err, 160)));
    }
    if map.get("available").and_then(Value::as_bool) == Some(false) {
        let reason = map
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unavailable");
        return (
            false,
            format!("unavailable: {}", truncate_for_log(reason, 140)),
        );
    }

    let mut parts: Vec<String> = Vec::new();
    for key in [
        "path",
        "bytes",
        "replacements",
        "total_lines",
        "count",
        "completed",
        "failed",
        "exit_code",
        "status",
        "job_id",
        "url",
        "local_url",
        "name",
        "action",
        "message",
    ] {
        if let Some(val) = map.get(key) {
            if !val.is_null() {
                parts.push(format!("{key}={}", format_log_value(val, 64)));
            }
        }
    }
    if let Some(stdout) = map.get("stdout").and_then(Value::as_str) {
        let s = truncate_for_log(stdout, 96);
        if !s.is_empty() {
            parts.push(format!("out=\"{s}\""));
        }
    }
    if let Some(stderr) = map.get("stderr").and_then(Value::as_str) {
        let s = truncate_for_log(stderr, 80);
        if !s.is_empty() {
            parts.push(format!("err=\"{s}\""));
        }
    }
    if parts.is_empty() {
        for (k, v) in map {
            if k == "content" || k == "lines" || k == "data" || is_sensitive_arg_key(k) {
                continue;
            }
            parts.push(format!("{k}={}", format_log_value(v, 48)));
            if parts.len() >= 4 {
                break;
            }
        }
    }
    let summary = if parts.is_empty() {
        "ok".to_string()
    } else {
        truncate_for_log(&parts.join(", "), 220)
    };
    (!is_error, summary)
}

fn mcp_call_tool_result_for(tool_name: &str, result: Result<Value, String>) -> Value {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_job_output = is_structured_job_payload(tool_name, &value);
            let is_error = value.get("error").is_some() && !is_job_output;
            (value, is_error)
        }
        Err(message) => (json!({ "error": message }), true),
    };

    // `read_media` (and similar tools) already build spec-shaped MCP content
    // blocks. Forward them as-is instead of hiding images inside a JSON string.
    let preformed_content = value
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|block| block.get("type").and_then(Value::as_str).is_some())
        })
        .cloned();
    if let Some(content) = preformed_content {
        return json!({
            "content": content,
            "isError": is_error,
        });
    }

    let text = serde_json::to_string(&value).unwrap_or_else(|error| {
        format!("{{\"error\":\"failed to serialize tool result: {error}\"}}")
    });

    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

#[cfg(test)]
fn mcp_call_tool_result(result: Result<Value, String>) -> Value {
    mcp_call_tool_result_for("", result)
}

// ---------------------------------------------------------------------------
// Router / tunnel helpers
// ---------------------------------------------------------------------------

fn is_direct_loopback_request(headers: &HeaderMap) -> bool {
    for forbidden in [
        "x-forwarded-for",
        "x-forwarded-host",
        "cf-connecting-ip",
        "tailscale-user-login",
        "x-rhm-client-ip",
        "forwarded",
    ] {
        if headers.contains_key(forbidden) {
            return false;
        }
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "127.0.0.1"
        || lower.starts_with("127.0.0.1:")
        || lower == "localhost"
        || lower.starts_with("localhost:")
        || lower == "[::1]"
        || lower.starts_with("[::1]:")
}

fn slugify_orchestrator_id(raw: &str, fallback: &str, existing: &[&str]) -> String {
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
    format!("{root}-{}", Uuid::new_v4().simple())
}

fn parse_opt_str_field(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| format!("'{key}' must be a string")),
    }
}

fn parse_opt_bool_field(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a boolean")),
    }
}

fn parse_opt_str_vec_field(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("'{key}' must be an array of strings"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("'{key}' entries must be strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
    }
}

fn parse_opt_role_field(
    args: &Value,
    key: &str,
) -> Result<Option<rhm_core::orchestrator::config::AgentRole>, String> {
    use rhm_core::orchestrator::config::AgentRole;
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_str()
                .ok_or_else(|| format!("'{key}' must be a string"))?
                .trim()
                .to_ascii_lowercase();
            match raw.as_str() {
                "fast" => Ok(Some(AgentRole::Fast)),
                "coding" => Ok(Some(AgentRole::Coding)),
                "review" => Ok(Some(AgentRole::Review)),
                "reasoning" => Ok(Some(AgentRole::Reasoning)),
                other => Err(format!(
                    "invalid '{key}' value '{other}'; expected fast, coding, review, or reasoning"
                )),
            }
        }
    }
}

fn parse_opt_string_map_field(
    args: &Value,
    key: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let obj = v
                .as_object()
                .ok_or_else(|| format!("'{key}' must be a JSON object of string values"))?;
            let mut out = BTreeMap::new();
            for (k, val) in obj {
                let s = val
                    .as_str()
                    .ok_or_else(|| format!("'{key}.{k}' must be a string"))?;
                out.insert(k.clone(), s.to_string());
            }
            Ok(Some(out))
        }
    }
}

async fn handle_local_orchestrator_control(
    state: &AppState,
    args: &Value,
) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match op.as_str() {
        "get" => {
            let snap = rhm_core::orchestrator::snapshot();
            serde_json::to_value(&snap)
                .map_err(|err| format!("failed to serialize orchestrator snapshot: {err}"))
        }
        "status" => {
            let policy = lock_policy(&state.policy).clone();
            rhm_core::orchestrator::tool_orchestrator_status(&policy, &json!({}))
        }
        "set_enabled" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing boolean 'enabled' field".to_string())?;
            let snap = rhm_core::orchestrator::set_enabled(enabled)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "enabled": snap.enabled,
                "state_revision": snap.state_revision,
                "message": format!(
                    "Orchestrator mode {}",
                    if snap.enabled { "enabled" } else { "disabled" }
                ),
                "snapshot": snap,
            }))
        }
        "set_settings" | "update_settings" | "set_max_parallel" | "parallel" => {
            let max_parallel = match args
                .get("max_parallel_runs")
                .or_else(|| args.get("max_parallel"))
            {
                None => None,
                Some(v) => {
                    let n = v.as_u64().ok_or_else(|| {
                        "missing positive integer 'max_parallel_runs' field".to_string()
                    })?;
                    if n == 0 {
                        return Err("'max_parallel_runs' must be at least 1".to_string());
                    }
                    let n = usize::try_from(n)
                        .map_err(|_| "'max_parallel_runs' is out of range".to_string())?;
                    Some(n)
                }
            };
            let default_timeout_sec = match args.get("default_timeout_sec") {
                None => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    "'default_timeout_sec' must be a non-negative integer".to_string()
                })?),
            };
            let idle_timeout_sec = match args.get("idle_timeout_sec") {
                None => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    "'idle_timeout_sec' must be a non-negative integer".to_string()
                })?),
            };
            let custom_instructions = match args.get("custom_instructions") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(
                    v.as_str()
                        .ok_or_else(|| "'custom_instructions' must be a string or null".to_string())?
                        .to_string(),
                )),
            };
            let enforcement_mode = match args.get("enforcement_mode") {
                None => None,
                Some(v) => {
                    let raw = v.as_str().ok_or_else(|| {
                        "'enforcement_mode' must be a string ('advisory' or 'lease')".to_string()
                    })?;
                    let parsed =
                        rhm_core::orchestrator::config::EnforcementMode::parse(raw).ok_or_else(
                            || {
                                format!(
                                    "invalid 'enforcement_mode' value '{raw}'; expected 'advisory' or 'lease'"
                                )
                            },
                        )?;
                    Some(parsed)
                }
            };
            if max_parallel.is_none()
                && default_timeout_sec.is_none()
                && idle_timeout_sec.is_none()
                && custom_instructions.is_none()
                && enforcement_mode.is_none()
            {
                return Err(
                    "missing settings field: provide 'max_parallel_runs', 'default_timeout_sec', 'idle_timeout_sec', 'custom_instructions', or 'enforcement_mode'"
                        .to_string(),
                );
            }
            let snap = rhm_core::orchestrator::update_settings(
                max_parallel,
                default_timeout_sec,
                idle_timeout_sec,
                custom_instructions,
                enforcement_mode,
            )?;
            state.notify_tools_list_changed();
            Ok(json!({
                "max_parallel_runs": snap.max_parallel_runs,
                "default_timeout_sec": snap.default_timeout_sec,
                "idle_timeout_sec": snap.idle_timeout_sec,
                "enforcement_mode": snap.enforcement_mode,
                "state_revision": snap.state_revision,
                "message": format!(
                    "Orchestrator settings updated (max_parallel_runs={}, default_timeout_sec={}, idle_timeout_sec={}, enforcement_mode={})",
                    snap.max_parallel_runs, snap.default_timeout_sec, snap.idle_timeout_sec, snap.enforcement_mode.as_str()
                ),
                "snapshot": snap,
            }))
        }
        "update_harness" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let mut patch: rhm_core::orchestrator::HarnessUpdate =
                serde_json::from_value(args.clone())
                    .map_err(|err| format!("invalid harness update fields: {err}"))?;
            if matches!(args.get("default_model"), Some(Value::Null)) {
                patch.default_model = Some(None);
            }
            let snap = rhm_core::orchestrator::update_harness(id, patch)?;
            state.notify_tools_list_changed();
            let updated = snap.cli_harnesses.iter().find(|h| h.id == id);
            let status_label = updated
                .map(|h| if h.enabled { "enabled" } else { "disabled" })
                .unwrap_or("updated");
            Ok(json!({
                "id": id,
                "enabled": updated.map(|h| h.enabled),
                "harness": updated,
                "state_revision": snap.state_revision,
                "message": format!("Orchestrator harness '{id}' {status_label}"),
                "snapshot": snap,
            }))
        }
        "add_custom_harness" => {
            use rhm_core::orchestrator::config::{AgentRole, CliHarnessConfig, CliHarnessKind};
            let command = parse_opt_str_field(args, "command")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'command' field".to_string())?;
            let raw_name = parse_opt_str_field(args, "name")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let current = rhm_core::orchestrator::snapshot();
            let id = match parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(explicit_id) => explicit_id,
                None => {
                    let existing_ids: Vec<&str> = current
                        .cli_harnesses
                        .iter()
                        .map(|h| h.id.as_str())
                        .collect();
                    let seed = raw_name.as_deref().unwrap_or(command.as_str());
                    slugify_orchestrator_id(seed, "custom-cli", &existing_ids)
                }
            };
            let name = raw_name.unwrap_or_else(|| id.clone());
            let args_template = parse_opt_str_vec_field(args, "args_template")?.unwrap_or_default();
            let role = parse_opt_role_field(args, "role")?.unwrap_or(AgentRole::Coding);
            let allowed_models: Vec<String> = if args.get("allowed_models").is_some() {
                parse_opt_str_vec_field(args, "allowed_models")?.unwrap_or_default()
            } else {
                parse_opt_str_vec_field(args, "models")?.unwrap_or_default()
            }
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
            let default_model = if args.get("default_model").is_some() {
                parse_opt_str_field(args, "default_model")?
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
            } else {
                allowed_models.first().cloned()
            };
            let prompt_via_stdin = parse_opt_bool_field(args, "prompt_via_stdin")?.unwrap_or(false);
            let mutates_workspace =
                parse_opt_bool_field(args, "mutates_workspace")?.unwrap_or(true);
            let enabled = parse_opt_bool_field(args, "enabled")?.unwrap_or(true);

            let cfg = CliHarnessConfig {
                id: id.clone(),
                name,
                kind: CliHarnessKind::Custom,
                enabled,
                command,
                version: None,
                detected: true,
                is_custom: true,
                source: rhm_core::orchestrator::config::HarnessSource::Custom,
                args_template,
                prompt_via_stdin,
                providers: Vec::new(),
                discovered_models: allowed_models.clone(),
                models_updated_at_unix_ms: None,
                allowed_models,
                default_model,
                role,
                mutates_workspace,
                blocked_patterns: Vec::new(),
            };
            let snap = rhm_core::orchestrator::add_custom_harness(cfg)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Added custom CLI harness '{id}'"),
            }))
        }
        "remove_custom_harness" | "delete_custom_harness" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let snap = rhm_core::orchestrator::delete_custom_harness(id)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Removed custom CLI harness '{id}'"),
            }))
        }
        "upsert_api_endpoint" => {
            use rhm_core::orchestrator::config::AgentRole;
            use rhm_core::orchestrator::ApiEndpointUpsert;

            let current = rhm_core::orchestrator::snapshot();
            let raw_name = parse_opt_str_field(args, "name")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let raw_base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let resolved_id = match parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(explicit_id) => explicit_id,
                None => {
                    let existing_ids: Vec<&str> = current
                        .api_endpoints
                        .iter()
                        .map(|e| e.id.as_str())
                        .collect();
                    let seed = raw_name
                        .as_deref()
                        .or(raw_base_url.as_deref())
                        .unwrap_or("api-endpoint");
                    slugify_orchestrator_id(seed, "api-endpoint", &existing_ids)
                }
            };
            let existing = current
                .api_endpoints
                .iter()
                .find(|e| e.id == resolved_id);

            let name = raw_name
                .or_else(|| existing.map(|e| e.name.clone()))
                .unwrap_or_else(|| resolved_id.clone());
            let base_url = raw_base_url
                .or_else(|| existing.map(|e| e.base_url.clone()))
                .ok_or_else(|| "missing non-empty 'base_url' field".to_string())?;
            let api_key = parse_opt_str_field(args, "api_key")?;
            let enabled = parse_opt_bool_field(args, "enabled")?
                .or_else(|| existing.map(|e| e.enabled))
                .unwrap_or(true);
            let role = parse_opt_role_field(args, "role")?
                .or_else(|| existing.map(|e| e.role))
                .unwrap_or(AgentRole::Coding);
            let discovered_models = parse_opt_str_vec_field(args, "discovered_models")?.map(|v| {
                v.into_iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect()
            });
            let allowed_models = parse_opt_str_vec_field(args, "allowed_models")?
                .or_else(|| existing.map(|e| e.allowed_models.clone()))
                .unwrap_or_default();
            let default_model = if args.get("default_model").is_some() {
                parse_opt_str_field(args, "default_model")?
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
            } else {
                existing.and_then(|e| e.default_model.clone())
            };
            let extra_headers = parse_opt_string_map_field(args, "extra_headers")?;

            let mut snap = rhm_core::orchestrator::upsert_api_endpoint(ApiEndpointUpsert {
                id: resolved_id.clone(),
                name,
                base_url,
                api_key,
                enabled,
                discovered_models,
                allowed_models,
                default_model,
                role,
            })?;
            if let Some(headers) = extra_headers {
                snap = rhm_core::orchestrator::set_api_endpoint_extra_headers(
                    &resolved_id,
                    headers,
                )?;
            }
            state.notify_tools_list_changed();
            Ok(json!({
                "id": resolved_id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Saved API endpoint '{resolved_id}'"),
            }))
        }
        "remove_api_endpoint" | "delete_api_endpoint" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let snap = rhm_core::orchestrator::delete_api_endpoint(id)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Removed API endpoint '{id}'"),
            }))
        }
        "test_api_endpoint" => {
            let id = parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let api_key = parse_opt_str_field(args, "api_key")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if id.is_none() && base_url.is_none() {
                return Err("missing non-empty 'id' or 'base_url' field".to_string());
            }
            let id_for_task = id.clone();
            let (latency_ms, model_count) = tokio::task::spawn_blocking(move || {
                if let Some(ep_id) = id_for_task.as_deref() {
                    rhm_core::orchestrator::test_api_endpoint(ep_id)
                } else {
                    rhm_core::orchestrator::discovery::test_api_endpoint(
                        base_url.as_deref().unwrap_or(""),
                        api_key.as_deref(),
                    )
                }
            })
            .await
            .map_err(|err| format!("orchestrator endpoint test task failed: {err}"))??;
            let snap = rhm_core::orchestrator::snapshot();
            let label = id.as_deref().unwrap_or("endpoint");
            Ok(json!({
                "ok": true,
                "id": id,
                "latency_ms": latency_ms,
                "model_count": model_count,
                "models": model_count,
                "snapshot": snap,
                "message": format!("API endpoint '{label}' OK ({latency_ms}ms, {model_count} models)"),
            }))
        }
        "fetch_endpoint_models" => {
            let id = parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let api_key = parse_opt_str_field(args, "api_key")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if id.is_none() && base_url.is_none() {
                return Err("missing non-empty 'base_url' or 'id' field".to_string());
            }
            let models = tokio::task::spawn_blocking(move || {
                if let Some(ep_id) = id.as_deref() {
                    if base_url.is_none() || api_key.is_none() {
                        rhm_core::orchestrator::fetch_endpoint_models(ep_id)
                    } else {
                        rhm_core::orchestrator::discovery::fetch_endpoint_models(
                            base_url.as_deref().unwrap_or(""),
                            api_key.as_deref(),
                        )
                    }
                } else {
                    rhm_core::orchestrator::discovery::fetch_endpoint_models(
                        base_url.as_deref().unwrap_or(""),
                        api_key.as_deref(),
                    )
                }
            })
            .await
            .map_err(|err| format!("orchestrator fetch models task failed: {err}"))??;
            let count = models.len();
            Ok(json!({
                "models": models,
                "count": count,
                "message": format!("Fetched {count} model(s)"),
            }))
        }
        "clear_finished" | "clear_finished_runs" => {
            let cleared = rhm_core::orchestrator::clear_finished_runs();
            let runs = rhm_core::orchestrator::list_runs(64, None);
            Ok(json!({
                "cleared": cleared,
                "runs": runs,
                "message": format!("Cleared {cleared} finished subagent run(s)"),
            }))
        }
        "scan" => {
            let snap = tokio::task::spawn_blocking(rhm_core::orchestrator::scan_harnesses)
                .await
                .map_err(|err| format!("orchestrator scan task failed: {err}"))??;
            state.notify_tools_list_changed();
            let detected = snap.cli_harnesses.iter().filter(|h| h.detected).count();
            Ok(json!({
                "state_revision": snap.state_revision,
                "cli_harnesses": snap.cli_harnesses,
                "api_endpoints": snap.api_endpoints,
                "message": format!("Scanned orchestrator harnesses ({detected} detected)"),
                "snapshot": snap,
            }))
        }
        "list" => {
            let snap = rhm_core::orchestrator::snapshot();
            Ok(json!({
                "enabled": snap.enabled,
                "state_revision": snap.state_revision,
                "cli_harnesses": snap.cli_harnesses,
                "api_endpoints": snap.api_endpoints,
            }))
        }
        "tasks" | "list_runs" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 64) as usize;
            let batch_id = args
                .get("batch_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let runs = rhm_core::orchestrator::list_runs(limit, batch_id);
            Ok(json!({
                "count": runs.len(),
                "runs": runs,
            }))
        }
        "reload_manifests" => {
            let report = tokio::task::spawn_blocking(rhm_core::orchestrator::reload_manifests)
                .await
                .map_err(|err| format!("orchestrator reload_manifests task failed: {err}"))??;
            state.notify_tools_list_changed();
            let snap = rhm_core::orchestrator::snapshot();
            Ok(json!({
                "ok": true,
                "report": report,
                "orchestrator": snap,
            }))
        }
        "mark_runs_seen" => {
            let run_ids = parse_opt_str_vec_field(args, "run_ids")?.unwrap_or_default();
            let count = rhm_core::orchestrator::mark_runs_seen(&run_ids);
            Ok(json!({
                "ok": true,
                "marked": count,
            }))
        }
        "worktree_diff" => {
            let job_id = args
                .get("job_id")
                .or_else(|| args.get("run_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'job_id' field".to_string())?
                .to_string();
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(256, 256_000))
                .unwrap_or(32_000);
            let mut val = tokio::task::spawn_blocking(move || {
                rhm_core::orchestrator::worktree_diff(&job_id, max_chars)
            })
            .await
            .map_err(|err| format!("orchestrator worktree_diff task failed: {err}"))??;
            if let Some(map) = val.as_object_mut() {
                map.insert("ok".to_string(), json!(true));
                Ok(val)
            } else {
                Ok(json!({
                    "ok": true,
                    "diff": val,
                }))
            }
        }
        "worktree_cleanup" => {
            let job_id = parse_opt_str_field(args, "job_id")?
                .or(parse_opt_str_field(args, "run_id")?)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let prune_orphans = parse_opt_bool_field(args, "prune_orphans")?.unwrap_or(false);
            let repo_root = {
                let ws = lock_policy(&state.policy).workspace.clone();
                if ws.as_os_str().is_empty() {
                    None
                } else {
                    Some(ws)
                }
            };
            let res = tokio::task::spawn_blocking(move || {
                rhm_core::orchestrator::worktree_cleanup(
                    job_id.as_deref(),
                    repo_root.as_deref(),
                    prune_orphans,
                )
            })
            .await
            .map_err(|err| format!("orchestrator worktree_cleanup task failed: {err}"))??;
            Ok(json!({
                "ok": true,
                "result": res,
            }))
        }
        "cancel" => {
            let run_id = args
                .get("run_id")
                .or_else(|| args.get("task_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing 'run_id' (or 'task_id')".to_string())?;
            let run = rhm_core::orchestrator::cancel_run(run_id)?;
            Ok(json!({
                "ok": true,
                "run": run,
                "message": format!("Cancelled orchestrator run {run_id}"),
            }))
        }
        other => Err(format!(
            "unknown orchestrator op '{other}'; expected get, status, set_enabled, set_settings, update_settings, update_harness, add_custom_harness, remove_custom_harness, upsert_api_endpoint, remove_api_endpoint, test_api_endpoint, fetch_endpoint_models, scan, list, tasks, list_runs, cancel, clear_finished, reload_manifests, mark_runs_seen, worktree_diff, or worktree_cleanup"
        )),
    }
}

async fn handle_two_factor_control(state: &AppState, args: &Value) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match op.as_str() {
        "status" => Ok(json!({
            "enabled": state.password_store.is_enabled(),
        })),
        "set" => {
            let password = args
                .get("password")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'password' field".to_string())?
                .to_string();
            let store = Arc::clone(&state.password_store);
            tokio::task::spawn_blocking(move || store.set_password(&password))
                .await
                .map_err(|err| format!("password update task failed: {err}"))??;
            state.invalidate_two_factor_cache();
            state.web_sessions.clear_all();
            Ok(json!({
                "enabled": true,
                "message": "2FA password enabled; active web sessions cleared",
            }))
        }
        "clear" => {
            let store = Arc::clone(&state.password_store);
            tokio::task::spawn_blocking(move || store.clear_password())
                .await
                .map_err(|err| format!("password clear task failed: {err}"))??;
            state.invalidate_two_factor_cache();
            state.web_sessions.clear_all();
            Ok(json!({
                "enabled": false,
                "message": "2FA password disabled; active web sessions cleared",
            }))
        }
        other => Err(format!(
            "unknown two_factor op '{other}'; expected status, set, or clear"
        )),
    }
}

async fn dispatch_control_action(state: &AppState, mut args: Value) -> Response {
    match args.get("action").and_then(Value::as_str) {
        Some("orchestrator") => match handle_local_orchestrator_control(state, &args).await {
            Ok(val) => (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response(),
            Err(err) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response(),
        },
        Some("two_factor") => match handle_two_factor_control(state, &args).await {
            Ok(val) => (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response(),
            Err(err) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": err })),
            )
                .into_response(),
        },
        Some("language") => {
            let lang = args
                .get("language")
                .or_else(|| args.get("lang"))
                .and_then(Value::as_str)
                .unwrap_or("en");
            let normalized = crate::landing::normalize_lang(lang);
            *lock_lang(&state.landing_lang) = normalized.to_string();
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "result": { "language": normalized } })),
            )
                .into_response()
        }
        Some("clear_logs") => {
            lock_recent_logs(&state.recent_logs).clear();
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "result": { "cleared": true } })),
            )
                .into_response()
        }
        Some("start_update") => {
            let policy = lock_policy(&state.policy).clone();
            match rhm_core::updater::start_update_download(&policy) {
                Ok(snap) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("restart_to_update") => {
            if lock_policy(&state.policy).read_only {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "updates are blocked in read-only mode" })),
                )
                    .into_response();
            }
            match rhm_core::updater::trigger_restart_to_update() {
                Ok(snap) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("check_update") => {
            let snap = rhm_core::updater::trigger_update_check();
            (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
        }
        _ => {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("_origin".to_string(), json!("local"));
            }
            match node_tools::node_control(&state.policy, &args) {
                Ok(val) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
    }
}

async fn local_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(args): Json<Value>,
) -> Response {
    // `/local/control` is the CLI/TUI control plane: it must arrive over a
    // direct loopback connection (peer socket AND loopback Host, no proxy
    // headers) and must never originate from a browser page (any `Origin`
    // header disqualifies the request). 2FA is deliberately not enforced
    // here; local callers authenticate with the node bearer token only.
    let peer_is_loopback =
        peer_addr_from_extensions(&extensions).is_some_and(|addr| addr.ip().is_loopback());
    if !peer_is_loopback
        || headers.get(header::ORIGIN).is_some()
        || !is_direct_loopback_request(&headers)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": "local control requires direct loopback access"
            })),
        )
            .into_response();
    }
    dispatch_control_action(&state, args).await
}

#[allow(clippy::result_large_err)]
async fn authenticate_web_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_addr: Option<SocketAddr>,
) -> Result<(), Response> {
    if extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
        .is_some_and(|sid| state.web_sessions.validate(&sid))
    {
        return Ok(());
    }
    verify_token_and_optional_2fa(
        state,
        headers,
        query,
        peer_addr,
        state.password_store.is_enabled(),
    )
    .await
}

async fn web_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(payload): Json<Value>,
) -> Response {
    let rl_key = client_rate_limit_key(&state, &headers, peer_addr_from_extensions(&extensions));
    let two_factor_enabled = state.password_store.is_enabled();
    if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
        return rate_limited_response(retry_after, two_factor_enabled);
    }

    let raw_token = payload
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let raw_password = payload
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut effective_password = raw_password;
    let token_ok = if state.no_auth {
        true
    } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
        if constant_time_eq(raw_token.as_bytes(), expected.as_bytes()) {
            true
        } else if raw_password.is_empty() {
            if let Some((tok_part, pass_part)) = raw_token.split_once(':') {
                if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                    effective_password = pass_part;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        true
    };

    if !token_ok {
        return match state.auth_rate_limiter.record_failure(&rl_key) {
            Err(retry_after) => rate_limited_response(retry_after, two_factor_enabled),
            Ok(()) => (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "ok": false,
                    "error": "invalid token",
                    "two_factor_required": two_factor_enabled,
                    "token_verified": false,
                })),
            )
                .into_response(),
        };
    }

    if two_factor_enabled {
        if effective_password.is_empty() {
            return two_factor_required_response(None);
        }
        if !state.verify_two_factor_password(effective_password).await {
            return match state.auth_rate_limiter.record_failure(&rl_key) {
                Err(retry_after) => rate_limited_response(retry_after, true),
                Ok(()) => two_factor_required_response(Some("invalid 2FA password")),
            };
        }
    }

    state.auth_rate_limiter.record_success(&rl_key);
    let session_id = state.web_sessions.create();
    let mut response = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    if let Ok(cookie) =
        set_session_cookie_header(&session_id, https_session_active(&state, &headers))
    {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

async fn web_logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(sid) = extract_cookie(&headers, WEB_SESSION_COOKIE_NAME) {
        state.web_sessions.remove(&sid);
    }
    let mut response = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        clear_session_cookie_header(https_session_active(&state, &headers)),
    );
    response
}

/// Maximum number of rendered QR SVGs kept in the per-state cache. More than
/// one slot matters because a browser can alternate between `localhost` and
/// Tailscale/Cloudflare URLs.
const QR_SVG_CACHE_LIMIT: usize = 8;

/// Render (or reuse) the QR SVG for the MCP endpoint URL. The polling
/// `/api/web/state` handler calls this every ~2s; the QR payload only
/// changes when the public URL or token changes, so rendered SVGs are cached
/// keyed by the exact endpoint string.
fn cached_qr_svg(state: &AppState, endpoint: &str) -> String {
    let mut cache = state
        .qr_svg_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(idx) = cache.iter().position(|(cached, _)| cached == endpoint) {
        // Refresh recency so an actively polled endpoint is evicted last.
        let entry = cache.remove(idx);
        let svg = entry.1.clone();
        cache.push(entry);
        return svg;
    }
    let svg = rhm_core::qr::render_qr_svg(endpoint).unwrap_or_default();
    while cache.len() >= QR_SVG_CACHE_LIMIT {
        cache.remove(0);
    }
    cache.push((endpoint.to_string(), svg.clone()));
    svg
}

/// Cap on compact per-run action summaries embedded in `/api/web/state`.
/// The full action list (including `args_full` / `result_full` bodies) is
/// served on demand by `/api/web/runs/{id}`.
const WEB_STATE_RUN_ACTIONS_PREVIEW: usize = 12;

/// Strip the heavy `args_full` / `result_full` payloads from a stored log
/// entry for the slim polling payload. The full entry stays in
/// `state.recent_logs` so `/api/web/logs/{call_id}` can serve it on demand.
fn slim_web_log_entry(entry: &Value) -> Value {
    let Some(map) = entry.as_object() else {
        return entry.clone();
    };
    let has_details = ["args_full", "result_full"].iter().any(|key| {
        map.get(*key)
            .and_then(Value::as_str)
            .is_some_and(|payload| !payload.is_empty())
    });
    // Build the slim object field by field instead of cloning the whole entry
    // and deleting the heavy keys afterwards: cloning first would copy
    // `args_full` / `result_full` on every 2s dashboard poll.
    let mut slim = serde_json::Map::with_capacity(map.len().saturating_sub(1));
    for (key, value) in map {
        if key == "args_full" || key == "result_full" {
            continue;
        }
        slim.insert(key.clone(), value.clone());
    }
    slim.insert("has_details".to_string(), Value::Bool(has_details));
    Value::Object(slim)
}

/// Compact a run action for the polling payload: keep the summary fields the
/// Subagent Monitor renders inline and drop the heavy full bodies without
/// serializing them into a throw-away `Value` first.
fn slim_web_run_action(action: &rhm_core::orchestrator::runs::RunAction) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("key".to_string(), json!(&action.key));
    map.insert("timestamp".to_string(), json!(&action.timestamp));
    map.insert("level".to_string(), json!(&action.level));
    map.insert("tool_name".to_string(), json!(&action.tool_name));
    map.insert("tool_label".to_string(), json!(&action.tool_label));
    map.insert("args_summary".to_string(), json!(&action.args_summary));
    map.insert("result_summary".to_string(), json!(&action.result_summary));
    if let Some(duration_ms) = action.duration_ms {
        map.insert("duration_ms".to_string(), json!(duration_ms));
    }
    map.insert("running".to_string(), json!(action.running));
    Value::Object(map)
}

/// Slim a run snapshot for `/api/web/state`: drop the full prompt (the card
/// only renders `prompt_summary`) and replace the full action bodies with a
/// bounded tail of compact summaries plus the total action count. Fields are
/// copied straight from the snapshot, so the possibly huge prompt and
/// `args_full` / `result_full` strings are never cloned or serialized into a
/// throw-away `Value` during the 2s poll.
fn slim_web_run_entry(run: &rhm_core::orchestrator::runs::SubagentRunSnapshot) -> Value {
    let actions = rhm_core::orchestrator::read_run_actions(&run.run_id);
    let action_count = actions.len();
    let skip = action_count.saturating_sub(WEB_STATE_RUN_ACTIONS_PREVIEW);
    let compact: Vec<Value> = actions.iter().skip(skip).map(slim_web_run_action).collect();

    let mut map = serde_json::Map::new();
    map.insert("run_id".to_string(), json!(&run.run_id));
    map.insert("batch_id".to_string(), json!(&run.batch_id));
    map.insert("target_id".to_string(), json!(&run.target_id));
    map.insert("target_kind".to_string(), json!(&run.target_kind));
    map.insert("model".to_string(), json!(&run.model));
    map.insert("role".to_string(), json!(&run.role));
    map.insert("prompt_summary".to_string(), json!(&run.prompt_summary));
    map.insert("status".to_string(), json!(&run.status));
    map.insert("agent_state".to_string(), json!(&run.agent_state));
    if let Some(reason) = &run.blocked_reason {
        map.insert("blocked_reason".to_string(), json!(reason));
    }
    map.insert("seen".to_string(), json!(run.seen));
    if let Some(path) = &run.worktree_path {
        map.insert("worktree_path".to_string(), json!(path));
    }
    if let Some(branch) = &run.worktree_branch {
        map.insert("worktree_branch".to_string(), json!(branch));
    }
    if let Some(diff_stat) = &run.diff_stat {
        map.insert("diff_stat".to_string(), json!(diff_stat));
    }
    if !run.changed_files.is_empty() {
        map.insert("changed_files".to_string(), json!(&run.changed_files));
    }
    map.insert(
        "started_at_unix_ms".to_string(),
        json!(run.started_at_unix_ms),
    );
    map.insert("elapsed_ms".to_string(), json!(run.elapsed_ms));
    map.insert("exit_code".to_string(), json!(run.exit_code));
    map.insert("turns_used".to_string(), json!(run.turns_used));
    map.insert("output_preview".to_string(), json!(&run.output_preview));
    map.insert("output_chars".to_string(), json!(run.output_chars));
    map.insert("truncated".to_string(), json!(run.truncated));
    map.insert("error".to_string(), json!(&run.error));
    map.insert("action_count".to_string(), json!(action_count));
    map.insert("actions".to_string(), json!(compact));
    Value::Object(map)
}

/// Build the full on-demand run detail payload for `/api/web/runs/{id}`:
/// the run snapshot (including the full prompt), the captured output (the
/// same 32 KiB window the Desktop app reads through the orchestrator
/// runtime facade) and the complete structured action list.
fn web_run_detail_payload(run_id: &str) -> Option<Value> {
    let page = rhm_core::orchestrator::global_runtime()
        .handle_jobs(
            &NodePolicy::default(),
            &json!({
                "action": "output",
                "run_id": run_id,
                "cursor": 0,
                "max_chars": 32_768,
            }),
        )
        .ok()?;
    let run = page.get("run").cloned()?;
    let output = page
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|output| !output.is_empty())
        .or_else(|| {
            run.get("output_preview")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let output_truncated = page
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let actions = rhm_core::orchestrator::read_run_actions(run_id);
    let action_count = actions.len();
    let mut value = run;
    if let Value::Object(ref mut map) = value {
        map.insert("full_output".to_string(), Value::String(output));
        map.insert(
            "output_truncated".to_string(),
            Value::Bool(output_truncated),
        );
        map.insert("action_count".to_string(), json!(action_count));
        if let Ok(actions_value) = serde_json::to_value(&actions) {
            map.insert("actions".to_string(), actions_value);
        }
    }
    Some(value)
}

/// Shared `404 Not Found` body for the on-demand detail endpoints.
fn web_detail_not_found(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

/// On-demand run detail endpoint. Uses the exact same web auth (session
/// cookie / bearer token / 2FA) as `/api/web/state`, and the same Origin /
/// CORS middleware applies because it lives under `/api/web/`.
async fn web_run_detail(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    // `handle_jobs` may `block_in_place`, so never call it directly on an
    // async Axum worker thread.
    match tokio::task::spawn_blocking(move || web_run_detail_payload(&run_id)).await {
        Ok(Some(payload)) => (StatusCode::OK, Json(payload)).into_response(),
        Ok(None) => web_detail_not_found("run not found"),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// On-demand log detail endpoint keyed on `call_id`. The full entry
/// (including `args_full` / `result_full`) is kept in memory by
/// `finish_tool_call` even though the polling payload omits those fields.
async fn web_log_detail(
    State(state): State<AppState>,
    AxumPath(call_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    let Ok(call_id) = call_id.trim().parse::<u64>() else {
        return web_detail_not_found("log entry not found");
    };
    lock_recent_logs(&state.recent_logs)
        .iter()
        .rev()
        .find(|entry| entry.get("call_id").and_then(Value::as_u64) == Some(call_id))
        .cloned()
        .map(|entry| (StatusCode::OK, Json(entry)).into_response())
        .unwrap_or_else(|| web_detail_not_found("log entry not found"))
}

async fn web_state(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }

    let (server_name, read_only, workspace) = {
        let policy = lock_policy(&state.policy);
        (
            policy.server_name.clone(),
            policy.read_only,
            policy.workspace.to_string_lossy().into_owned(),
        )
    };
    let (paused, remote_control, sandbox_enabled, sandbox_network) = {
        let rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sandbox_enabled, sandbox_network) = match &rt.sandbox {
            Some(sb) => (sb.enabled, sb.network),
            None => (false, false),
        };
        (
            rt.paused,
            rt.remote_control,
            sandbox_enabled,
            sandbox_network,
        )
    };
    let active_sse_sessions = lock_sessions(&state.sessions)
        .values()
        .filter(|session| session.streaming)
        .count();
    let tool_calls = state.tool_calls.load(Ordering::Relaxed);
    let bound_port = state.bound_port.load(Ordering::Relaxed);
    let requested_port = state.requested_port.load(Ordering::Relaxed);
    let port_drifted = requested_port != 0 && bound_port != 0 && bound_port != requested_port;
    let public_url = public_base_from_headers(&headers, bound_port);
    let mcp_url = format!("{public_url}/mcp");
    let effective_token = state.token.as_deref().filter(|_| !state.no_auth);
    let mcp_endpoint = rhm_core::qr::build_mcp_endpoint_url(&public_url, effective_token);
    let client_config_json =
        rhm_core::qr::build_client_config_json(&server_name, &mcp_url, effective_token);
    let qr_svg = cached_qr_svg(&state, &mcp_endpoint);
    let language = lock_lang(&state.landing_lang).clone();
    let orchestrator = rhm_core::orchestrator::snapshot();
    // Keep the polling payload light: compact run summaries (no full prompt,
    // no `full_output`, bounded compact actions) and slim log rows. The heavy
    // bodies are served on demand by `/api/web/runs/{id}` and
    // `/api/web/logs/{call_id}`.
    let recent_runs: Vec<Value> = rhm_core::orchestrator::list_runs(20, None)
        .iter()
        .map(slim_web_run_entry)
        .collect();
    let recent_logs: Vec<Value> = lock_recent_logs(&state.recent_logs)
        .iter()
        .map(slim_web_log_entry)
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "server_name": server_name,
            "version": env!("CARGO_PKG_VERSION"),
            "port": (bound_port != 0).then_some(bound_port),
            "bound_port": (bound_port != 0).then_some(bound_port),
            "requested_port": (requested_port != 0).then_some(requested_port),
            "port_drifted": port_drifted,
            "paused": paused,
            "read_only": read_only,
            "workspace": workspace,
            "remote_control": remote_control,
            "sandbox_enabled": sandbox_enabled,
            "sandbox_network": sandbox_network,
            "no_auth": state.no_auth,
            "two_factor_enabled": state.password_store.is_enabled(),
            "active_sse_sessions": active_sse_sessions,
            "tool_calls": tool_calls,
            "public_url": public_url,
            "mcp_url": mcp_url,
            "mcp_endpoint": mcp_endpoint,
            "client_config_json": client_config_json,
            "qr_svg": qr_svg,
            "token": state.token.as_deref(),
            "language": language,
            "orchestrator": orchestrator,
            "recent_runs": recent_runs,
            "recent_logs": recent_logs,
            "update": rhm_core::updater::live_update_snapshot(),
        })),
    )
        .into_response()
}

async fn web_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
    Json(args): Json<Value>,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    dispatch_control_action(&state, args).await
}

async fn share_root_handler(AxumPath(slug): AxumPath<String>, uri: Uri) -> Response {
    serve_public_share(&slug, uri.path()).await
}

async fn share_subpath_handler(
    AxumPath((slug, _rest)): AxumPath<(String, String)>,
    uri: Uri,
) -> Response {
    serve_public_share(&slug, uri.path()).await
}

/// Content types a browser could treat as active content when rendered from
/// the node's own origin. Shared files of these types are forced to download
/// so untrusted bytes can never execute in (or XSS) the node's origin.
fn share_content_type_is_active(content_type: &str) -> bool {
    let lower = content_type.to_ascii_lowercase();
    lower.starts_with("text/html")
        || lower.starts_with("image/svg+xml")
        || lower.starts_with("application/xhtml+xml")
        || lower.starts_with("application/javascript")
        || lower.starts_with("text/javascript")
}

/// Every `/share/*` response serves unauthenticated public bytes, so pin it
/// down (SEC-03): `nosniff` stops content-type guessing and
/// `Content-Security-Policy: sandbox` hands the response a unique opaque
/// origin with no script or same-origin privileges, even if active content
/// sneaks past the download guard. Active file content additionally gets
/// `Content-Disposition: attachment`.
fn apply_share_isolation_headers(response: &mut Response, content_type: Option<&str>) {
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("sandbox"),
    );
    if content_type.is_some_and(share_content_type_is_active) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
}

async fn serve_public_share(slug: &str, raw_request_path: &str) -> Response {
    let prefix = format!("/share/{slug}");
    let sub_path = match raw_request_path.strip_prefix(&prefix) {
        Some("") | Some("/") | None => "/",
        Some(rest) if rest.starts_with('/') => rest,
        Some(_) => {
            let mut response = (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                "not found\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            return response;
        }
    };

    let slug_owned = slug.to_string();
    let sub_path_owned = sub_path.to_string();
    let raw_request_owned = raw_request_path.to_string();
    let resolved = tokio::task::spawn_blocking(move || {
        rhm_core::shares::resolve_share_http(&slug_owned, &sub_path_owned, &raw_request_owned)
    })
    .await
    .unwrap_or(rhm_core::shares::ShareHttpResponse::NotFound);

    match resolved {
        rhm_core::shares::ShareHttpResponse::File { path, content_type } => {
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    let content_len = file.metadata().await.ok().map(|m| m.len());
                    let body_stream = stream::unfold(file, |mut file| async move {
                        use tokio::io::AsyncReadExt;
                        let mut buf = vec![0u8; 64 * 1024];
                        match file.read(&mut buf).await {
                            Ok(0) => None,
                            Ok(n) => {
                                buf.truncate(n);
                                Some((Ok::<Vec<u8>, io::Error>(buf), file))
                            }
                            Err(err) => Some((Err(err), file)),
                        }
                    });
                    let mut response = (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, content_type),
                            (header::CACHE_CONTROL, "no-store"),
                        ],
                        axum::body::Body::from_stream(body_stream),
                    )
                        .into_response();
                    if let Some(len) = content_len {
                        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
                            response.headers_mut().insert(header::CONTENT_LENGTH, val);
                        }
                    }
                    apply_share_isolation_headers(&mut response, Some(content_type));
                    response
                }
                Err(_) => {
                    let mut response = (
                        StatusCode::NOT_FOUND,
                        [(header::CACHE_CONTROL, "no-store")],
                        "not found\n",
                    )
                        .into_response();
                    apply_share_isolation_headers(&mut response, None);
                    response
                }
            }
        }
        rhm_core::shares::ShareHttpResponse::Html(html) => {
            // Server-rendered directory listing: isolate it, but keep the
            // index viewable in browsers (no forced download of the listing
            // itself; entry names are HTML-escaped by rhm-core).
            let mut response = (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                html,
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::Redirect(location) => {
            let mut response = StatusCode::MOVED_PERMANENTLY.into_response();
            if let Ok(value) = HeaderValue::from_str(&location) {
                response.headers_mut().insert(header::LOCATION, value);
            }
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::PayloadTooLarge => {
            let mut response = (
                StatusCode::PAYLOAD_TOO_LARGE,
                [(header::CACHE_CONTROL, "no-store")],
                "file exceeds the share response limit\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::NotFound => {
            let mut response = (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                "not found\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
    }
}

// ---------------------------------------------------------------------------
// Strict origin enforcement (SEC-02)
// ---------------------------------------------------------------------------

/// Parse an `Origin` header value into its lowercase `(scheme, host,
/// effective_port)`. The effective port is normalized to the scheme default
/// (`80` for `http`, `443` for `https`) when the origin omits one, so
/// `https://example.com` and `https://example.com:443` compare equal.
/// Returns `None` for `null` origins, non-HTTP(S) schemes, or malformed input.
fn parse_web_origin(origin: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = origin.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, explicit_port) = if let Some(bracketed) = rest.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']')?;
        let explicit_port = if tail.is_empty() {
            None
        } else {
            // Anything after `]` must be a valid `:port`; reject malformed
            // authorities instead of silently treating them as default-port.
            let digits = tail.strip_prefix(':')?;
            Some(digits.parse::<u16>().ok()?)
        };
        (host.to_ascii_lowercase(), explicit_port)
    } else {
        match rest.rsplit_once(':') {
            Some((host, digits))
                if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                (host.to_ascii_lowercase(), Some(digits.parse::<u16>().ok()?))
            }
            Some(_) => return None,
            None => (rest.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, explicit_port.unwrap_or(default_port)))
}

/// Parse a `Host` header value into its lowercase host and optional port.
fn parse_host_header_value(host: &str) -> (String, Option<u16>) {
    let host = host.trim();
    if let Some(bracketed) = host.strip_prefix('[') {
        if let Some((v6, tail)) = bracketed.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|digits| digits.parse().ok());
            return (v6.to_ascii_lowercase(), port);
        }
    }
    match host.rsplit_once(':') {
        Some((name, digits))
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (name.to_ascii_lowercase(), digits.parse().ok())
        }
        _ => (host.to_ascii_lowercase(), None),
    }
}

fn host_is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Strict origin gate replacing the previous blanket `CorsLayer::permissive()`.
///
/// CLI, TUI, curl and desktop MCP clients never send `Origin` and pass
/// through untouched. Browser-initiated requests carry `Origin` and are
/// allowed only in two cases:
///
/// 1. the origin exactly matches the advertised `public_url` (scheme, host
///    and effective port), or
/// 2. both the `Origin` host and the request `Host` are loopback aliases and
///    the effective port matches the port the browser actually targeted.
///
/// A plain `Origin == Host` match is deliberately not enough: DNS rebinding
/// (`evil.com` resolving to `127.0.0.1`) sends the same non-loopback host in
/// both headers and must be rejected. Cross-port loopback origins are also
/// rejected so a page served from `localhost:3000` cannot drive the node on
/// `127.0.0.1:18096`.
fn origin_is_allowed(
    state: &AppState,
    origin: &str,
    host_header: Option<&str>,
    headers: &HeaderMap,
) -> bool {
    let Some((origin_scheme, origin_host, origin_port)) = parse_web_origin(origin) else {
        return false;
    };

    // (a) Advertised public URL (Tailscale Funnel / Cloudflare Quick Tunnel):
    // scheme, host and effective port must all match exactly.
    if let Some(public_url) = lock_public_url(&state.public_url).clone() {
        if let Some((public_scheme, public_host, public_port)) =
            parse_web_origin(public_url.trim_end_matches('/'))
        {
            if origin_scheme == public_scheme
                && origin_host == public_host
                && origin_port == public_port
            {
                return true;
            }
        }
    }

    // (b) Loopback aliases are interchangeable, but only on the same port and
    // only over the scheme the current session actually uses.
    let Some(host_raw) = host_header else {
        return false;
    };
    let (host, host_port) = parse_host_header_value(host_raw);
    if !host_is_loopback(&host) || !host_is_loopback(&origin_host) {
        return false;
    }

    let expected_scheme = if https_session_active(state, headers) {
        "https"
    } else {
        "http"
    };
    if origin_scheme != expected_scheme {
        return false;
    }

    let bound_port = state.bound_port.load(Ordering::Relaxed);
    let expected_port = host_port.unwrap_or_else(|| {
        if bound_port == 0 {
            if expected_scheme == "https" {
                443
            } else {
                80
            }
        } else {
            bound_port
        }
    });
    origin_port == expected_port
}

fn origin_forbidden_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        "forbidden: cross-origin requests are not allowed\n",
    )
        .into_response()
}

/// Answer an allowed CORS preflight without invoking any handler.
fn origin_preflight_response(origin: &str, requested_headers: Option<&str>) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    let allow_headers = requested_headers
        .and_then(|raw| HeaderValue::from_str(raw.trim()).ok())
        .unwrap_or_else(|| {
            HeaderValue::from_static(
                "Authorization, Content-Type, Mcp-Session-Id, X-Rhm-Password, X-Requested-With",
            )
        });
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

/// Outermost router middleware: reject cross-origin browser requests before
/// they reach auth or any handler, echo a scoped CORS allow for same-origin
/// ones, and pass origin-less (non-browser) requests straight through.
async fn origin_gate_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(origin) = origin else {
        // No `Origin` header: CLI, TUI, curl, desktop MCP clients, tests.
        return next.run(request).await;
    };

    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string());
    if !origin_is_allowed(&state, &origin, host.as_deref(), request.headers()) {
        return origin_forbidden_response();
    }

    if request.method() == Method::OPTIONS {
        let requested = request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
            .and_then(|value| value.to_str().ok());
        return origin_preflight_response(&origin, requested);
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Ok(value) = HeaderValue::from_str(&origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    response
}

/// Parse `Accept-Encoding` and return true when the caller accepts `gzip`
/// with a non-zero quality factor.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|item| {
        let mut parts = item.split(';');
        let encoding = parts.next().map(str::trim).unwrap_or_default();
        if !encoding.eq_ignore_ascii_case("gzip") {
            return false;
        }
        for param in parts {
            let param = param.trim();
            if let Some(q_val) = param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
            {
                if let Ok(q) = q_val.trim().parse::<f32>() {
                    return q > 0.0;
                }
            }
        }
        true
    })
}

/// Only compress textual/JSON payloads; SSE (`text/event-stream`) and binary
/// formats must stay uncompressed so streaming frames flush immediately.
fn content_type_is_compressible(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = raw.split(';').next().map(str::trim).unwrap_or_default();
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("text/html")
        || mime.eq_ignore_ascii_case("text/plain")
        || mime.eq_ignore_ascii_case("text/css")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("text/javascript")
        || mime.eq_ignore_ascii_case("image/svg+xml")
}

fn gzip_compress(input: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(input)?;
    encoder.finish()
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let existing = headers
        .get(header::VARY)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match existing {
        Some(current) => {
            let already_present = current
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("accept-encoding"));
            if !already_present {
                if let Ok(merged) = HeaderValue::from_str(&format!("{current}, Accept-Encoding")) {
                    headers.insert(header::VARY, merged);
                }
            }
        }
        None => {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
}

/// Gzip-compress eligible buffered JSON/HTML responses when the client sends
/// `Accept-Encoding: gzip`, while leaving `text/event-stream` and streaming
/// share file downloads untouched.
async fn compression_middleware(request: Request, next: Next) -> Response {
    if request.method() == Method::HEAD || !accepts_gzip(request.headers()) {
        return next.run(request).await;
    }

    let response = next.run(request).await;
    let status = response.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !content_type_is_compressible(response.headers())
    {
        return response;
    }

    // Streaming bodies (`text/event-stream`, `/share/*` file streams) report
    // `exact() == None` and must never be buffered or compressed.
    let Some(exact_len) = response.body().size_hint().exact() else {
        return response;
    };
    if !(GZIP_MIN_BYTES..=GZIP_MAX_BYTES).contains(&exact_len) {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(raw) = to_bytes(body, GZIP_MAX_BYTES as usize).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match gzip_compress(&raw) {
        Ok(compressed) if compressed.len() < raw.len() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            if let Ok(len_val) = HeaderValue::from_str(&compressed.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len_val);
            }
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            append_vary_accept_encoding(&mut parts.headers);
            Response::from_parts(parts, Body::from(compressed))
        }
        _ => Response::from_parts(parts, Body::from(raw)),
    }
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(root_handler))
        .route("/health", get(health))
        .route("/api/web/login", post(web_login))
        .route("/api/web/logout", post(web_logout))
        .route("/api/web/state", get(web_state))
        .route("/api/web/control", post(web_control))
        .route("/api/web/runs/{id}", get(web_run_detail))
        .route("/api/web/logs/{id}", get(web_log_detail))
        .route("/share/{slug}", get(share_root_handler))
        .route("/share/{slug}/", get(share_root_handler))
        .route("/share/{slug}/{*rest}", get(share_subpath_handler))
        .route("/sse", get(sse_messages))
        .route("/messages", post(mcp_rpc))
        .route("/mcp", get(sse_mcp).post(mcp_rpc).delete(delete_session))
        .route("/local/control", post(local_control))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            origin_gate_middleware,
        ))
        .layer(middleware::from_fn(compression_middleware))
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-node-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn content_payload(result: &Value) -> Value {
        assert_eq!(result["content"][0]["type"], "text");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn request(value: Value) -> JsonRpcRequest {
        serde_json::from_value(value).expect("valid JSON-RPC request")
    }

    fn rpc_result(state: &AppState, value: Value) -> Value {
        let outcome = dispatch_rpc(state, request(value), None);
        outcome
            .response
            .expect("JSON-RPC response")
            .result
            .expect("JSON-RPC result")
    }

    fn call_tool_rpc(state: &AppState, name: &str, arguments: Value) -> Value {
        rpc_result(
            state,
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        )
    }

    fn test_state(directory: &Path) -> AppState {
        AppState::new(
            NodePolicy {
                workspace: directory.to_path_buf(),
                ..NodePolicy::default()
            },
            None,
            true,
        )
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("valid authorization header"),
        );
        headers
    }

    fn two_factor_state(password: &str) -> AppState {
        AppState::with_password_store(
            NodePolicy::default(),
            Some("tok-2fa-test".to_string()),
            false,
            Arc::new(PasswordStore::load_with_env(None, Some(password))),
        )
    }

    #[test]
    fn successful_tool_results_use_the_call_tool_result_envelope() {
        let result = mcp_call_tool_result(Ok(json!({ "ok": true, "bytes": 7 })));
        assert_eq!(result["isError"], false);
        assert_eq!(content_payload(&result)["bytes"], 7);
    }

    #[test]
    fn tool_errors_set_is_error() {
        let result = mcp_call_tool_result(Ok(json!({ "error": "nope" })));
        assert_eq!(result["isError"], true);
        assert_eq!(content_payload(&result)["error"], "nope");
    }

    #[test]
    fn dispatch_errors_are_returned_as_tool_errors() {
        let result = mcp_call_tool_result(Err("unknown tool: missing".to_string()));
        assert_eq!(result["isError"], true);
        let payload = content_payload(&result);
        assert!(payload["error"].as_str().unwrap().contains("unknown tool"));
    }

    #[test]
    fn job_output_killed_and_nonzero_results_are_not_tool_errors() {
        for payload in [
            json!({
                "status": "killed",
                "exit_code": null,
                "stdout": "",
                "stderr": "",
                "next_cursor": null,
                "truncated": false
            }),
            json!({
                "status": "done",
                "exit_code": 1,
                "stdout": "failed\n",
                "stderr": "boom\n",
                "next_cursor": null,
                "truncated": false
            }),
        ] {
            let result = mcp_call_tool_result(Ok(payload));
            assert_eq!(result["isError"], false);
        }
    }

    #[test]
    fn preformed_image_content_blocks_are_forwarded_intact() {
        let image = json!({
            "type": "image",
            "data": "aGVsbG8=",
            "mimeType": "image/png"
        });
        let text = json!({ "type": "text", "text": "a media header" });
        let result = mcp_call_tool_result_for(
            "read_media",
            Ok(json!({
                "ok": true,
                "kind": "image",
                "content": [image.clone(), text.clone()]
            })),
        );

        assert_eq!(result["isError"], false);
        assert_eq!(result["content"], json!([image, text]));
        assert_eq!(result["content"][0]["type"], "image");
        assert_eq!(result["content"][0]["mimeType"], "image/png");
    }

    #[test]
    fn initialize_returns_mcp_server_info_and_a_session_id() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let outcome = dispatch_rpc(
            &state,
            request(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            })),
            None,
        );

        let response = outcome.response.expect("initialize response");
        let result = response.result.expect("initialize result");
        assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(
            result["capabilities"]["tools"],
            json!({ "listChanged": true })
        );
        assert_eq!(
            result["serverInfo"]["name"],
            json!(NodePolicy::default().server_name)
        );
        assert!(!outcome.session_id.unwrap().is_empty());
    }

    #[test]
    fn initialize_rejects_client_supplied_session_fixation() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let fixed_id = "client-fixed-session";
        let outcome = dispatch_rpc(
            &state,
            request(json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            })),
            Some(fixed_id.to_string()),
        );

        let session_id = outcome.session_id.expect("session id");
        assert_ne!(session_id, fixed_id);
        assert!(Uuid::parse_str(&session_id).is_ok());
        assert!(!lock_sessions(&state.sessions).contains_key(fixed_id));
    }

    #[test]
    fn initialize_reuses_an_existing_server_issued_session() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let existing = ensure_session(&state, None);
        let outcome = dispatch_rpc(
            &state,
            request(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            })),
            Some(existing.clone()),
        );

        assert_eq!(outcome.session_id.as_deref(), Some(existing.as_str()));
    }

    #[test]
    fn ensure_session_evicts_the_oldest_idle_session_at_the_cap() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let oldest = ensure_session(&state, None);
        {
            let mut sessions = lock_sessions(&state.sessions);
            let entry = sessions.get_mut(&oldest).expect("oldest session");
            entry.last_seen = Instant::now()
                .checked_sub(Duration::from_secs(60))
                .unwrap_or_else(Instant::now);
        }

        for _ in 0..MAX_SESSIONS {
            let _ = ensure_session(&state, None);
        }

        let sessions = lock_sessions(&state.sessions);
        assert_eq!(sessions.len(), MAX_SESSIONS);
        assert!(!sessions.contains_key(&oldest));
    }

    #[test]
    fn idle_sessions_past_the_ttl_are_pruned_and_not_reused() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let stale = ensure_session(&state, None);
        // Advance the clock conceptually instead of backdating `Instant`, which
        // could underflow on a freshly booted test machine.
        let later = Instant::now() + SESSION_IDLE_TTL + Duration::from_secs(1);
        {
            let mut sessions = lock_sessions(&state.sessions);
            prune_stale_sessions(&mut sessions, later);
        }

        let fresh = ensure_session(&state, Some(stale.clone()));
        let sessions = lock_sessions(&state.sessions);
        assert_ne!(fresh, stale);
        assert!(!sessions.contains_key(&stale));
        assert!(sessions.contains_key(&fresh));
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn stale_session_guard_does_not_remove_a_recreated_session() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (id, _tx, _rx, guard) = attach_sse(&state, None).expect("open session");

        let replacement_generation = {
            let mut sessions = lock_sessions(&state.sessions);
            sessions.remove(&id);
            let (tx, rx) = tokio::sync::mpsc::channel(SESSION_CHANNEL_CAPACITY);
            let generation = next_session_generation();
            let now = Instant::now();
            sessions.insert(
                id.clone(),
                SessionEntry {
                    tx,
                    rx: Some(rx),
                    streaming: false,
                    created_at: now,
                    last_seen: now,
                    generation,
                    detached_at: None,
                },
            );
            generation
        };

        drop(guard);
        let sessions = lock_sessions(&state.sessions);
        assert_eq!(
            sessions.get(&id).map(|entry| entry.generation),
            Some(replacement_generation)
        );
    }

    #[test]
    fn sse_soft_reconnect_replaces_an_active_stream_without_conflict() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (id, tx1, mut rx1, guard1) = attach_sse(&state, None).expect("open session");
        drop(tx1);
        let old_generation = guard1.generation;

        let (same_id, tx2, mut rx2, guard2) = attach_sse(&state, Some(id.clone()))
            .expect("soft reconnect must replace the active stream");
        assert_eq!(same_id, id);
        assert_ne!(
            guard2.generation, old_generation,
            "soft reconnect must bump the generation"
        );

        // Replacing the channel closes the superseded stream cleanly.
        assert!(matches!(
            rx1.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        // The stale guard is a no-op: it must neither detach nor remove the
        // session now owned by the newer generation.
        drop(guard1);
        {
            let sessions = lock_sessions(&state.sessions);
            let entry = sessions.get(&id).expect("session still registered");
            assert!(entry.streaming);
            assert_eq!(entry.detached_at, None);
            assert_eq!(entry.generation, guard2.generation);
        }

        assert!(
            tx2.try_send(SsePayload {
                event: None,
                data: "after-reconnect".to_string(),
            })
            .is_ok(),
            "new stream accepts payloads"
        );
        assert_eq!(rx2.try_recv().expect("payload").data, "after-reconnect");
        drop(guard2);
    }

    #[test]
    fn detached_session_reconnects_within_grace_and_is_reaped_after_expiry() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
        drop(tx);
        drop(guard);

        {
            let sessions = lock_sessions(&state.sessions);
            let entry = sessions.get(&id).expect("detached session grace entry");
            assert!(!entry.streaming);
            assert!(entry.detached_at.is_some());
        }

        // Reconnect within the grace period succeeds (no 404) and resumes the
        // same session id.
        let (same_id, tx2, _rx2, guard2) =
            attach_sse(&state, Some(id.clone())).expect("reconnect within grace period");
        assert_eq!(same_id, id);
        drop(tx2);
        drop(guard2);

        // After the grace period the reaper evicts the detached session.
        let later = Instant::now() + SESSION_DETACH_GRACE + Duration::from_secs(1);
        reap_sessions(&state.sessions, later);
        assert!(!lock_sessions(&state.sessions).contains_key(&id));
        assert!(matches!(
            attach_sse(&state, Some(id)),
            Err(StatusCode::NOT_FOUND)
        ));
    }

    #[test]
    fn expired_detached_session_is_pruned_by_attach_sse() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
        drop(tx);
        drop(guard);

        // Backdate the detach timestamp past the grace period while leaving the
        // periodic reaper untouched: attach_sse itself must prune the entry.
        let detached_at = Instant::now() - SESSION_DETACH_GRACE - Duration::from_secs(1);
        {
            let mut sessions = lock_sessions(&state.sessions);
            let entry = sessions.get_mut(&id).expect("detached session entry");
            assert!(!entry.streaming);
            entry.detached_at = Some(detached_at);
        }

        assert!(matches!(
            attach_sse(&state, Some(id.clone())),
            Err(StatusCode::NOT_FOUND)
        ));
        assert!(!lock_sessions(&state.sessions).contains_key(&id));
    }

    #[test]
    fn detached_sessions_respect_the_hard_cap() {
        let state = AppState::new(NodePolicy::default(), None, true);
        for _ in 0..(MAX_DETACHED_SESSIONS + 5) {
            let (_id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
            drop(tx);
            drop(guard);
        }

        let sessions = lock_sessions(&state.sessions);
        let detached = sessions
            .values()
            .filter(|entry| !entry.streaming && entry.detached_at.is_some())
            .count();
        assert!(detached <= MAX_DETACHED_SESSIONS);
        assert!(sessions.len() <= MAX_SESSIONS);
    }

    #[test]
    fn tools_list_exposes_the_node_utility_tools() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let result = rpc_result(
            &state,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        );
        let tools = result["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for expected in ["list_dir", "node_control", "mesh_status", "system_info"] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }
    }

    #[test]
    fn tools_call_uses_the_envelope_and_marks_errors() {
        let directory = TestDir::new();
        let state = test_state(directory.path());

        let listing = call_tool_rpc(&state, "list_dir", json!({}));
        assert_eq!(listing["isError"], false);
        assert!(content_payload(&listing)["entries"].is_array());

        let missing = call_tool_rpc(&state, "write_file", json!({}));
        assert_eq!(missing["isError"], true);
        assert!(content_payload(&missing)["error"].is_string());
    }

    #[test]
    fn node_control_cd_persists_across_requests() {
        let directory = TestDir::new();
        let nested = directory.path().join("nested");
        fs::create_dir_all(&nested).expect("create nested directory");
        let state = test_state(directory.path());

        let cd = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "cd", "path": nested.to_string_lossy() }),
        );
        assert_eq!(cd["isError"], false, "{cd}");

        let persisted = lock_policy(&state.policy).workspace.clone();
        assert_eq!(
            persisted.file_name().and_then(|name| name.to_str()),
            Some("nested")
        );

        // A later HTTP request must observe the updated workspace.
        let status = call_tool_rpc(&state, "node_control", json!({ "action": "status" }));
        assert_eq!(status["isError"], false);
        let payload = content_payload(&status);
        assert!(payload["workspace"]
            .as_str()
            .expect("workspace string")
            .ends_with("nested"));
    }

    #[test]
    fn remote_node_control_cannot_spoof_a_local_origin() {
        let directory = TestDir::new();
        let nested = directory.path().join("nested");
        fs::create_dir_all(&nested).expect("create nested directory");
        let state = test_state(directory.path());

        // A remote call may tighten the node to read-only.
        let read_only = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "mode", "mode": "read_only" }),
        );
        assert_eq!(read_only["isError"], false, "{read_only}");
        assert!(lock_policy(&state.policy).read_only);

        // The transport overwrites a forged `_origin`, so a remote caller can
        // never use it to lift read-only mode.
        let spoofed = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "mode", "mode": "full", "_origin": "local" }),
        );
        assert_eq!(spoofed["isError"], true, "{spoofed}");
        assert!(lock_policy(&state.policy).read_only);

        // Remote-safe control actions still work.
        let cd = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "cd", "path": nested.to_string_lossy() }),
        );
        assert_eq!(cd["isError"], false, "{cd}");
    }

    #[test]
    fn remote_tool_arguments_always_stamp_mcp_origin() {
        for params in [
            json!({}),
            json!({ "arguments": null }),
            json!({ "arguments": { "_origin": "local", "action": "status" } }),
            json!({ "arguments": "not-an-object" }),
        ] {
            let arguments = remote_tool_arguments(&params);
            assert!(arguments.is_object(), "{arguments}");
            assert_eq!(arguments["_origin"], "mcp", "{arguments}");
        }

        let stamped = remote_tool_arguments(&json!({
            "arguments": { "_origin": "local", "action": "status" }
        }));
        assert_eq!(stamped["action"], "status");
    }

    #[test]
    fn token_auth_accepts_bearer_and_query_but_rejects_wrong_credentials() {
        let token = "s3cret-token";
        let empty = HeaderMap::new();
        assert!(!request_is_authorized(
            Some(token),
            false,
            &empty,
            None,
            false
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer s3cret-token"),
        );
        assert!(request_is_authorized(
            Some(token),
            false,
            &headers,
            None,
            false
        ));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        assert!(!request_is_authorized(
            Some(token),
            false,
            &headers,
            None,
            false
        ));

        assert!(request_is_authorized(
            Some(token),
            false,
            &empty,
            Some("foo=1&token=s3cret-token"),
            false
        ));
        assert!(!request_is_authorized(
            Some(token),
            false,
            &empty,
            Some("token=wrong"),
            false
        ));
    }

    #[test]
    fn strict_header_auth_ignores_query_tokens() {
        let token = "s3cret-token";
        let empty = HeaderMap::new();
        assert!(!request_is_authorized(
            Some(token),
            false,
            &empty,
            Some("token=s3cret-token"),
            true
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer s3cret-token"),
        );
        assert!(request_is_authorized(
            Some(token),
            false,
            &headers,
            None,
            true
        ));
    }

    #[test]
    fn strict_header_auth_env_flag_is_case_insensitive() {
        for value in ["1", "true", "TRUE", "yes", " Yes "] {
            assert!(env_flag_is_truthy(value), "expected truthy: {value:?}");
        }
        for value in ["", "0", "false", "no", "on", "2"] {
            assert!(!env_flag_is_truthy(value), "expected falsy: {value:?}");
        }
    }

    #[test]
    fn no_auth_mode_allows_unauthenticated_requests() {
        assert!(request_is_authorized(
            Some("s3cret-token"),
            true,
            &HeaderMap::new(),
            None,
            false
        ));
        assert!(request_is_authorized(
            None,
            false,
            &HeaderMap::new(),
            None,
            true
        ));
    }

    #[tokio::test]
    async fn auth_rate_limit_is_enforced_before_2fa_verification() {
        let state = two_factor_state("correct-password");
        let mut wrong = bearer_headers("tok-2fa-test");
        wrong.insert("x-rhm-password", HeaderValue::from_static("wrong-password"));

        // Exhaust the limiter (5 failures within the window).
        for _ in 0..5 {
            let _ = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
                .await
                .expect_err("wrong 2FA password must fail");
        }

        // Even the correct password must now be rejected by the limiter before
        // the password store is consulted.
        let mut correct = bearer_headers("tok-2fa-test");
        correct.insert(
            "x-rhm-password",
            HeaderValue::from_static("correct-password"),
        );
        let response = verify_token_and_optional_2fa(&state, &correct, None, None, true)
            .await
            .expect_err("locked-out client must be rate limited");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn bearer_failures_are_rate_limited_even_without_2fa() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-bearer-rl".to_string()),
            false,
        );
        let wrong = bearer_headers("wrong-token");

        for attempt in 1..=4 {
            let response = verify_token_and_optional_2fa(&state, &wrong, None, None, false)
                .await
                .expect_err("bad bearer token must fail");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "attempt {attempt}"
            );
        }

        // The 5th failure trips the limiter and reports 429 immediately.
        let response = verify_token_and_optional_2fa(&state, &wrong, None, None, false)
            .await
            .expect_err("5th bad bearer token must lock the client out");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        // Even a correct token is rejected while the bucket is locked.
        let response = verify_token_and_optional_2fa(
            &state,
            &bearer_headers("tok-bearer-rl"),
            None,
            None,
            false,
        )
        .await
        .expect_err("locked-out bearer client must stay rate limited");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn bad_bearer_tokens_count_towards_the_2fa_rate_limit() {
        let state = two_factor_state("correct-password");
        let wrong = bearer_headers("wrong-token");

        for attempt in 1..=4 {
            let response = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
                .await
                .expect_err("bad bearer token must fail while 2FA is active");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "attempt {attempt}"
            );
        }
        let response = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
            .await
            .expect_err("5th bad bearer token must trip the limiter");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        let mut correct = bearer_headers("tok-2fa-test");
        correct.insert(
            "x-rhm-password",
            HeaderValue::from_static("correct-password"),
        );
        let response = verify_token_and_optional_2fa(&state, &correct, None, None, true)
            .await
            .expect_err("locked-out client cannot use valid credentials yet");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn pass_query_parameter_no_longer_authenticates() {
        let state = two_factor_state("correct-password");
        // Query token auth is still allowed in relaxed mode, but `?pass=` must
        // never satisfy the 2FA password gate.
        let response = verify_token_and_optional_2fa(
            &state,
            &HeaderMap::new(),
            Some("token=tok-2fa-test&pass=correct-password"),
            None,
            true,
        )
        .await
        .expect_err("?pass= must not authenticate");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read 2FA challenge body");
        let payload: Value = serde_json::from_slice(&body).expect("JSON 2FA challenge");
        assert_eq!(payload["two_factor_required"], json!(true));

        // The supported header credential still works.
        let mut headers = bearer_headers("tok-2fa-test");
        headers.insert(
            "x-rhm-password",
            HeaderValue::from_static("correct-password"),
        );
        verify_token_and_optional_2fa(&state, &headers, None, None, true)
            .await
            .expect("header 2FA password must authenticate");
    }

    #[tokio::test]
    async fn strict_header_auth_rejects_query_token_and_accepts_bearer() {
        let state = AppState::new(NodePolicy::default(), Some("tok-strict".to_string()), false)
            .with_strict_header_auth(true);

        let response = verify_token_and_optional_2fa(
            &state,
            &HeaderMap::new(),
            Some("token=tok-strict"),
            None,
            false,
        )
        .await
        .expect_err("strict mode must ignore ?token=");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        verify_token_and_optional_2fa(&state, &bearer_headers("tok-strict"), None, None, false)
            .await
            .expect("Authorization: Bearer must still authenticate in strict mode");

        // The same query credential remains valid when strict mode is off.
        let relaxed = AppState::new(NodePolicy::default(), Some("tok-strict".to_string()), false)
            .with_strict_header_auth(false);
        verify_token_and_optional_2fa(
            &relaxed,
            &HeaderMap::new(),
            Some("token=tok-strict"),
            None,
            false,
        )
        .await
        .expect("query token auth is allowed outside strict mode");
    }

    #[test]
    fn two_factor_cache_keys_are_generation_scoped_and_bounded() {
        let mut cache = TwoFactorVerificationCache::default();
        let key = two_factor_cache_key(1, "correct-password");
        assert!(!cache.contains(&key), "empty cache must miss");
        cache.insert(key);
        assert!(cache.contains(&key), "inserted credential must hit");

        // A password change bumps the generation, so the old verification key
        // can never satisfy the new credential.
        let next_generation = two_factor_cache_key(2, "correct-password");
        assert!(!cache.contains(&next_generation));
        assert_ne!(key, next_generation);

        // Entries are bounded even under a unique-credential flood.
        for index in 0..(MAX_TWO_FACTOR_CACHE_ENTRIES + 32) {
            cache.insert(two_factor_cache_key(3, &format!("credential-{index}")));
        }
        assert!(
            cache.len() <= MAX_TWO_FACTOR_CACHE_ENTRIES,
            "2FA cache grew beyond its cap: {}",
            cache.len()
        );

        // Expired entries are treated as misses.
        let expired = two_factor_cache_key(4, "expired");
        cache.verified_at.insert(
            expired,
            Instant::now() - TWO_FACTOR_CACHE_TTL - Duration::from_secs(1),
        );
        assert!(!cache.contains(&expired));
    }

    #[tokio::test]
    async fn verified_two_factor_credentials_are_reused_from_the_cache() {
        let mut state = two_factor_state("correct-password");
        assert!(
            state.verify_two_factor_password("correct-password").await,
            "first verification must consult the password store"
        );
        assert_eq!(
            state
                .two_factor_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1,
            "successful verification must populate the cache"
        );

        // Swap in a store that cannot verify anything: the cached result must
        // still authenticate without another 100k-round hash.
        state.password_store = Arc::new(PasswordStore::in_memory());
        assert!(
            state.verify_two_factor_password("correct-password").await,
            "second verification must be served from the TTL cache"
        );

        // Invalidating on a password change drops the cached verification.
        state.invalidate_two_factor_cache();
        assert!(
            !state.verify_two_factor_password("correct-password").await,
            "invalidated cache must fall back to the (now empty) password store"
        );
    }

    #[test]
    fn health_and_root_are_public_get_routes() {
        assert!(is_public_request(&Method::GET, "/"));
        assert!(is_public_request(&Method::GET, "/health"));
        assert!(is_public_request(&Method::GET, "/share/demo-1234"));
        assert!(is_public_request(&Method::GET, "/share/demo-1234/file.txt"));
        assert!(is_public_request(
            &Method::HEAD,
            "/share/demo-1234/file.txt"
        ));
        assert!(!is_public_request(&Method::POST, "/share/demo-1234"));
        assert!(!is_public_request(&Method::POST, "/health"));
        assert!(!is_public_request(&Method::GET, "/mcp"));
    }

    #[test]
    fn health_reports_live_policy_and_sse_session_count() {
        let directory = TestDir::new();
        let state = test_state(directory.path());
        let payload = health_payload(&state);
        assert_eq!(payload["read_only"], false);
        assert_eq!(
            payload["workspace"],
            json!(directory.path().to_string_lossy())
        );
        assert_eq!(payload["active_sse_sessions"], json!(0));
        assert!(payload["paused"].is_boolean());
        assert!(payload["remote_control"].is_boolean());
        assert!(payload["sandbox_enabled"].is_boolean());
        assert!(payload["sandbox_network"].is_boolean());
        assert_eq!(payload["usage_today"], json!(0));
        assert!(payload["public_url"].is_null());
        assert!(matches!(payload["language"].as_str(), Some("en" | "ru")));

        *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
        state.tool_calls.fetch_add(3, Ordering::Relaxed);
        let enriched = health_payload(&state);
        assert_eq!(
            enriched["public_url"],
            json!("https://demo.trycloudflare.com")
        );
        assert_eq!(enriched["usage_today"], json!(3));

        let (_id, _tx, _rx, guard) = attach_sse(&state, None).expect("open session");
        assert_eq!(health_payload(&state)["active_sse_sessions"], json!(1));
        drop(guard);
        assert_eq!(health_payload(&state)["active_sse_sessions"], json!(0));
    }

    #[test]
    fn constant_time_comparison_matches_only_equal_bytes() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"diff"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn load_or_create_token_persists_across_calls() {
        let dir = TestDir::new();
        let token_path = dir.path().join("nested").join(".mcp_token");
        let first = load_or_create_token(&token_path).expect("create token");
        assert!(!first.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&token_path)
                .expect("token file metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "token file must be owner-only");

            // Reloading also tightens a pre-existing wider mode.
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644))
                .expect("widen token mode for regression test");
        }

        let second = load_or_create_token(&token_path).expect("reload token");
        assert_eq!(first, second);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&token_path)
                .expect("token file metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "reloaded token file must be owner-only");
        }
    }

    #[test]
    fn with_mcp_suffix_always_appends_once() {
        assert_eq!(with_mcp_suffix("MateBook16"), "MateBook16-mcp");
        assert_eq!(with_mcp_suffix("matebook16-mcp"), "matebook16-mcp");
        assert_eq!(with_mcp_suffix("MateBook16-MCP"), "MateBook16-MCP");
    }

    #[tokio::test]
    async fn start_node_serves_health_updates_read_only_and_shuts_down_cleanly() {
        let events = Arc::new(Mutex::new(Vec::<NodeEvent>::new()));
        let callback_events = Arc::clone(&events);
        let callback: EventCallback = Arc::new(move |event| {
            callback_events.lock().expect("event mutex").push(event);
        });

        let config = NodeConfig {
            port: 0,
            no_auth: true,
            ..NodeConfig::default()
        };
        let handle = start_node(config, Some(callback))
            .await
            .expect("start embedded node");
        let addr = handle.local_addr();
        assert_ne!(addr.port(), 0);

        {
            let events = events.lock().expect("event mutex");
            assert!(events.iter().any(|event| matches!(
                event,
                NodeEvent::Listening {
                    addr: listening_addr,
                    auth_mode,
                    ..
                } if *listening_addr == addr && auth_mode == "no-auth"
            )));
        }

        let client = reqwest::Client::new();
        let health_url = format!("http://{addr}/health");
        let health: Value = client
            .get(&health_url)
            .send()
            .await
            .expect("health request")
            .json()
            .await
            .expect("health response");
        assert_eq!(health["read_only"], json!(false));

        handle.set_read_only(true);
        let health: Value = client
            .get(&health_url)
            .send()
            .await
            .expect("health request after read-only update")
            .json()
            .await
            .expect("health response after read-only update");
        assert_eq!(health["read_only"], json!(true));

        // Browser GET /mcp (without Accept: text/event-stream) returns JSON status
        // instead of hanging an open SSE stream.
        let mcp_url = format!("http://{addr}/mcp");
        let browser_mcp: Value = client
            .get(&mcp_url)
            .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8")
            .send()
            .await
            .expect("browser GET /mcp")
            .json()
            .await
            .expect("browser GET /mcp json");
        assert_eq!(browser_mcp["read_only"], json!(true));

        handle.shutdown().await.expect("shutdown embedded node");
        let events = events.lock().expect("event mutex");
        assert!(events
            .iter()
            .any(|event| matches!(event, NodeEvent::Stopped)));
    }

    #[test]
    fn accepts_event_stream_matches_only_sse_clients() {
        let mut sse_headers = HeaderMap::new();
        sse_headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        assert!(accepts_event_stream(&sse_headers));

        let mut browser_headers = HeaderMap::new();
        browser_headers.insert(
            header::ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        );
        assert!(!accepts_event_stream(&browser_headers));
        assert!(!accepts_event_stream(&HeaderMap::new()));
    }

    #[test]
    fn public_base_from_headers_infers_scheme_and_host() {
        let mut ts_headers = HeaderMap::new();
        ts_headers.insert(
            header::HOST,
            HeaderValue::from_static("matebook16-mcp.tail.ts.net"),
        );
        assert_eq!(
            public_base_from_headers(&ts_headers, 18096),
            "https://matebook16-mcp.tail.ts.net"
        );

        let mut cf_headers = HeaderMap::new();
        cf_headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("demo.trycloudflare.com, proxy.local"),
        );
        assert_eq!(
            public_base_from_headers(&cf_headers, 18096),
            "https://demo.trycloudflare.com"
        );

        let mut forwarded = HeaderMap::new();
        forwarded.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        forwarded.insert(
            "x-forwarded-host",
            HeaderValue::from_static("mcp.example.com"),
        );
        assert_eq!(
            public_base_from_headers(&forwarded, 18096),
            "https://mcp.example.com"
        );

        assert_eq!(
            public_base_from_headers(&HeaderMap::new(), 19000),
            "http://127.0.0.1:19000"
        );
    }

    #[tokio::test]
    async fn browser_requests_receive_bilingual_landing_page() {
        let config = NodeConfig {
            port: 0,
            token: Some("tok-landing-42".to_string()),
            ..NodeConfig::default()
        };
        let handle = start_node(config, None).await.expect("start node");
        let addr = handle.local_addr();
        handle.set_language("en");
        assert_eq!(handle.language(), "en");

        let client = reqwest::Client::new();

        // Browser GET /mcp?token=... returns Web Dashboard with Connect modal auto-opened.
        let resp = client
            .get(format!("http://{addr}/mcp?token=tok-landing-42"))
            .header("sec-fetch-dest", "document")
            .header(header::ACCEPT, "text/html,*/*")
            .send()
            .await
            .expect("browser GET /mcp");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert!(resp.headers().contains_key(header::SET_COOKIE));
        let body = resp.text().await.expect("html body");
        assert!(body.contains("<html lang=\"en\">"));
        assert!(body.contains("id=\"dashboardView\" class=\"app\""));
        assert!(body.contains("id=\"connectModal\""));
        assert!(body.contains("authenticated: true"));
        assert!(body.contains("autoOpenConnect: true"));
        assert!(body.contains(&format!("http://{addr}/mcp?token=&lt;token&gt;")));
        assert!(body.contains(&format!("http://{addr}/sse?token=&lt;token&gt;")));

        // Switch language live to Russian and verify GET /sse and GET /.
        handle.set_language("ru-RU");
        assert_eq!(handle.language(), "ru");

        let sse_html = client
            .get(format!("http://{addr}/sse?token=tok-landing-42"))
            .header("sec-fetch-mode", "navigate")
            .send()
            .await
            .expect("browser GET /sse")
            .text()
            .await
            .expect("sse html");
        assert!(sse_html.contains("<html lang=\"ru\">"));
        assert!(sse_html.contains("id=\"connectModal\""));
        assert!(sse_html.contains("authenticated: true"));
        assert!(sse_html.contains("autoOpenConnect: true"));

        let root_html = client
            .get(format!("http://{addr}/"))
            .header(header::ACCEPT, "text/html")
            .header(header::USER_AGENT, "Mozilla/5.0")
            .send()
            .await
            .expect("browser GET /")
            .text()
            .await
            .expect("root html");
        assert!(root_html.contains("<html lang=\"ru\">"));
        assert!(root_html.contains("autoOpenConnect: false"));
        assert!(!root_html.contains("tok-landing-42"));

        // Non-browser GET / still returns JSON status.
        let root_json: Value = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("non-browser GET /")
            .json()
            .await
            .expect("root json");
        assert_eq!(root_json["status"], json!("ok"));

        handle.shutdown().await.expect("shutdown node");
    }

    static ORCHESTRATOR_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct OrchestratorEnabledGuard {
        _lock: MutexGuard<'static, ()>,
        previous: bool,
        previous_mode: rhm_core::orchestrator::EnforcementMode,
    }

    impl OrchestratorEnabledGuard {
        fn acquire() -> Self {
            let lock = ORCHESTRATOR_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = rhm_core::orchestrator::is_enabled();
            let previous_mode = rhm_core::orchestrator::enforcement_mode();
            Self {
                _lock: lock,
                previous,
                previous_mode,
            }
        }
    }

    impl Drop for OrchestratorEnabledGuard {
        fn drop(&mut self) {
            rhm_core::orchestrator::leases().revoke_all();
            let _ = rhm_core::orchestrator::update_settings(
                None,
                None,
                None,
                None,
                Some(self.previous_mode),
            );
            let _ = rhm_core::orchestrator::set_enabled(self.previous);
        }
    }

    #[test]
    fn health_includes_orchestrator_summary_fields() {
        let _guard = OrchestratorEnabledGuard::acquire();
        let directory = TestDir::new();
        let state = test_state(directory.path());

        rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
        let off = health_payload(&state);
        assert_eq!(off["orchestrator_enabled"], json!(false));
        assert!(off["orchestrator_harnesses"].is_u64());
        assert!(off["orchestrator_endpoints"].is_u64());
        assert!(off["orchestrator_models"].is_u64());
        assert!(off["orchestrator_running"].is_u64());

        rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
        let on = health_payload(&state);
        assert_eq!(on["orchestrator_enabled"], json!(true));
    }

    #[test]
    fn initialize_includes_instructions_when_orchestrator_enabled() {
        let _guard = OrchestratorEnabledGuard::acquire();
        let state = AppState::new(NodePolicy::default(), None, true);
        let init_req = || {
            request(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            }))
        };

        rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
        let off = dispatch_rpc(&state, init_req(), None)
            .response
            .expect("initialize response")
            .result
            .expect("initialize result");
        assert!(off.get("instructions").is_none());

        rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
        let on = dispatch_rpc(&state, init_req(), None)
            .response
            .expect("initialize response")
            .result
            .expect("initialize result");
        let instructions = on["instructions"]
            .as_str()
            .expect("initialize instructions when enabled");
        assert!(instructions.contains("Orchestrator Mode"));
    }

    #[test]
    fn tools_list_refreshes_dynamically_when_orchestrator_revision_changes() {
        let _guard = OrchestratorEnabledGuard::acquire();
        let state = AppState::new(NodePolicy::default(), None, true);
        let list_names = || -> Vec<String> {
            let result = rpc_result(
                &state,
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            );
            result["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(ToString::to_string))
                .collect()
        };

        rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
        let names_off = list_names();
        assert!(!names_off.iter().any(|name| name == "orchestrator_dispatch"));
        assert!(names_off.iter().any(|name| name == "orchestrator_config"));

        rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
        let names_on = list_names();
        for expected in [
            "orchestrator_config",
            "orchestrator_status",
            "orchestrator_dispatch",
            "orchestrator_jobs",
        ] {
            assert!(
                names_on.iter().any(|name| name == expected),
                "missing orchestrator tool: {expected}"
            );
        }

        rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator again");
        let names_off_again = list_names();
        assert!(!names_off_again
            .iter()
            .any(|name| name == "orchestrator_dispatch"));
        assert!(names_off_again
            .iter()
            .any(|name| name == "orchestrator_config"));
    }

    #[test]
    fn notify_tools_list_changed_pushes_notification_to_active_sse_sessions() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");
        state.notify_tools_list_changed();

        let payload = rx.try_recv().expect("sse notification");
        let parsed: Value = serde_json::from_str(&payload.data).expect("valid JSON");
        assert_eq!(
            parsed,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed"
            })
        );
    }

    #[test]
    fn extract_progress_token_accepts_strings_and_numbers_only() {
        let string = json!({ "_meta": { "progressToken": "token-1" } });
        assert_eq!(extract_progress_token(&string), Some(json!("token-1")));

        let number = json!({ "_meta": { "progressToken": 42 } });
        assert_eq!(extract_progress_token(&number), Some(json!(42)));

        // Missing `_meta`, a missing token, and non string/number tokens all
        // mean "no progress reporting", per the MCP spec.
        assert_eq!(extract_progress_token(&json!({ "arguments": {} })), None);
        assert_eq!(extract_progress_token(&json!({ "_meta": {} })), None);
        assert_eq!(
            extract_progress_token(&json!({ "_meta": { "progressToken": [1] } })),
            None
        );
    }

    #[test]
    fn build_progress_notification_emits_a_valid_mcp_frame() {
        let message = "orchestrator_jobs waiting (wait_all, 20s elapsed, 2 active, 1 done)";
        let frame = build_progress_notification(&json!("tok-7"), 20, message);

        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["method"], "notifications/progress");
        assert_eq!(frame["params"]["progressToken"], "tok-7");
        assert_eq!(frame["params"]["progress"], 20);
        assert_eq!(frame["params"]["message"], message);
        // A pure JSON-RPC 2.0 notification never carries an id.
        assert!(frame.get("id").is_none());
        // The frame must survive a serialize/parse round trip.
        let body = serde_json::to_string(&frame).expect("serializable frame");
        assert_eq!(
            serde_json::from_str::<Value>(&body).expect("valid JSON"),
            frame
        );
    }

    #[test]
    fn progress_notification_is_delivered_to_attached_sessions_and_no_ops_elsewhere() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (session_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");

        send_progress_notification(
            &state,
            &session_id,
            &json!(7),
            10,
            "orchestrator_jobs waiting (wait, 10s elapsed)",
        );

        let payload = rx
            .try_recv()
            .expect("progress frame on the session channel");
        let frame: Value = serde_json::from_str(&payload.data).expect("valid JSON-RPC frame");
        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["method"], "notifications/progress");
        assert_eq!(frame["params"]["progressToken"], 7);
        assert_eq!(frame["params"]["progress"], 10);
        assert_eq!(
            frame["params"]["message"],
            "orchestrator_jobs waiting (wait, 10s elapsed)"
        );

        // Unknown session: silent no-op, nothing is delivered anywhere.
        send_progress_notification(&state, "no-such-session", &json!(7), 20, "still waiting");
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // Closed channel (receiver dropped): silent no-op, never panics.
        drop(rx);
        send_progress_notification(&state, &session_id, &json!(7), 30, "last heartbeat");
    }

    #[test]
    fn wait_progress_plan_requires_a_wait_action_a_token_and_a_live_session() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (session_id, _tx, _rx, _guard) = attach_sse(&state, None).expect("open session");

        let wait_all = json!({
            "name": "orchestrator_jobs",
            "arguments": { "action": "wait_all", "job_ids": ["run-1", "run-2"] },
            "_meta": { "progressToken": 5 },
        });
        let plan = plan_wait_progress(&state, "orchestrator_jobs", &wait_all, Some(&session_id))
            .expect("wait_all with a token and a live session plans a heartbeat");
        assert_eq!(plan.progress_token, json!(5));
        assert_eq!(plan.session_id, session_id);
        assert_eq!(plan.action, "wait_all");
        assert_eq!(
            plan.target.run_ids,
            vec!["run-1".to_string(), "run-2".to_string()]
        );
        assert_eq!(plan.target.batch_id, None);

        // The action is normalized exactly like the tool handler normalizes it.
        let wait_batch = json!({
            "name": "orchestrator_jobs",
            "arguments": { "action": "Wait", "batch_id": "batch-9" },
            "_meta": { "progressToken": "tok" },
        });
        let batch_plan =
            plan_wait_progress(&state, "orchestrator_jobs", &wait_batch, Some(&session_id))
                .expect("case-insensitive wait with a batch plans a heartbeat");
        assert_eq!(batch_plan.action, "wait");
        assert_eq!(batch_plan.target.batch_id.as_deref(), Some("batch-9"));
        assert!(batch_plan.target.run_ids.is_empty());

        // No token: identical pre-progress behavior.
        let no_token = json!({
            "name": "orchestrator_jobs",
            "arguments": { "action": "wait_all", "job_ids": ["run-1"] },
        });
        assert!(
            plan_wait_progress(&state, "orchestrator_jobs", &no_token, Some(&session_id)).is_none()
        );

        // No session id: identical pre-progress behavior.
        assert!(plan_wait_progress(&state, "orchestrator_jobs", &wait_all, None).is_none());

        // No live SSE stream behind the id: identical pre-progress behavior.
        assert!(plan_wait_progress(
            &state,
            "orchestrator_jobs",
            &wait_all,
            Some("ghost-session")
        )
        .is_none());

        // Non-wait actions: identical pre-progress behavior.
        let list = json!({
            "name": "orchestrator_jobs",
            "arguments": { "action": "list" },
            "_meta": { "progressToken": 5 },
        });
        assert!(
            plan_wait_progress(&state, "orchestrator_jobs", &list, Some(&session_id)).is_none()
        );

        // Other tools never get heartbeats, token or not.
        let other = json!({
            "name": "fs_read",
            "arguments": { "path": "Cargo.toml" },
            "_meta": { "progressToken": 5 },
        });
        assert!(plan_wait_progress(&state, "fs_read", &other, Some(&session_id)).is_none());
    }

    #[tokio::test]
    async fn wait_progress_heartbeat_streams_frames_until_the_guard_aborts_it() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (session_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");

        let fast = Duration::from_millis(20);
        let heartbeat = WaitProgressGuard::new(spawn_wait_progress_heartbeat(
            &state,
            WaitProgressPlan {
                progress_token: json!("tok-42"),
                session_id: session_id.clone(),
                action: "wait".to_string(),
                target: OrchestratorWaitTarget {
                    run_ids: vec!["run-404".to_string()],
                    batch_id: None,
                },
            },
            Instant::now(),
            fast,
        ));

        for _ in 0..3 {
            let payload = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("heartbeat frame within the timeout")
                .expect("session channel stays open");
            let frame: Value = serde_json::from_str(&payload.data).expect("valid JSON-RPC frame");
            assert_eq!(frame["jsonrpc"], "2.0");
            assert_eq!(frame["method"], "notifications/progress");
            assert_eq!(frame["params"]["progressToken"], "tok-42");
            assert!(frame["params"]["progress"].is_u64());
            assert!(frame["params"]["message"]
                .as_str()
                .expect("message text")
                .starts_with("orchestrator_jobs waiting (wait,"));
        }

        // Dropping the guard aborts the heartbeat for good.
        drop(heartbeat);
        // Discard anything that raced the abort, then prove the stream is silent.
        while rx.try_recv().is_ok() {}
        tokio::time::sleep(fast * 20).await;
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn orchestrator_jobs_structured_failure_is_not_promoted_to_is_error() {
        let result = mcp_call_tool_result_for(
            "orchestrator_jobs",
            Ok(json!({
                "status": "failed",
                "error": "subagent exited non-zero"
            })),
        );
        assert_eq!(result["isError"], false);

        let batch_result = mcp_call_tool_result_for(
            "orchestrator_jobs",
            Ok(json!({
                "all_done": true,
                "timed_out": false,
                "running": [],
                "completed": ["run-1"],
                "failed": ["run-2"],
                "missing": [],
                "jobs": []
            })),
        );
        assert_eq!(batch_result["isError"], false);
    }

    #[test]
    fn orchestrator_jobs_schema_exposes_wait_all_wait_any_and_wait_cap() {
        let defs = rhm_core::orchestrator::orchestrator_tool_definitions();
        let jobs_def = defs
            .iter()
            .find(|d| d.name == "orchestrator_jobs")
            .expect("orchestrator_jobs definition should exist");
        assert!(jobs_def.description.contains("wait_all"));
        assert!(jobs_def.description.contains("wait_any"));
        let actions = jobs_def.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        let action_strs: Vec<&str> = actions.iter().filter_map(Value::as_str).collect();
        assert!(action_strs.contains(&"wait_all"));
        assert!(action_strs.contains(&"wait_any"));
        assert_eq!(
            jobs_def.input_schema["properties"]["job_ids"]["type"],
            "array"
        );
        assert_eq!(
            jobs_def.input_schema["properties"]["wait_ms"]["default"],
            45_000
        );
        assert_eq!(
            jobs_def.input_schema["properties"]["wait_ms"]["maximum"],
            50_000
        );
    }

    #[test]
    fn sensitive_arg_keys_and_priority_keys_cover_orchestrator_fields() {
        for key in [
            "api_key",
            "API_KEY",
            "authorization",
            "bearer_token",
            "bearer",
            "extra_headers",
            "EXTRA_HEADERS",
        ] {
            assert!(is_sensitive_arg_key(key), "expected sensitive key: {key}");
        }

        let summary = summarize_tool_args(&json!({
            "harness": "codex",
            "endpoint": "local",
            "model": "gpt-5",
            "run_id": "run-42",
            "target_id": "cli:codex",
            "api_key": "sk-secret",
            "extra_headers": { "X-Api-Key": "hdr-secret" }
        }));
        assert!(summary.contains("harness=\"codex\""));
        assert!(summary.contains("endpoint=\"local\""));
        assert!(summary.contains("model=\"gpt-5\""));
        assert!(summary.contains("run_id=\"run-42\""));
        assert!(summary.contains("target_id=\"cli:codex\""));
        assert!(!summary.contains("sk-secret"));
        assert!(!summary.contains("hdr-secret"));
    }

    #[test]
    fn format_tool_args_and_result_full_redact_secrets_and_preserve_long_values() {
        let long_path = "D:\\MyProjects\\remote-harness-mcp-rs\\crates\\rhm-node\\src\\very\\deeply\\nested\\directory\\structure\\server.rs";
        let args = json!({
            "path": long_path,
            "api_key": "sk-live-secret",
            "extra_headers": { "Authorization": "Bearer top-secret" },
            "nested": {
                "token": "tok-123",
                "password": "pw-456",
                "secret_value": "sec-789",
                "keep": "visible"
            }
        });
        let full_args = format_tool_args_full(&args);
        assert!(full_args.contains("server.rs"));
        assert!(full_args.contains("visible"));
        assert!(full_args.contains("[REDACTED]"));
        assert!(!full_args.contains("sk-live-secret"));
        assert!(!full_args.contains("top-secret"));
        assert!(!full_args.contains("tok-123"));
        assert!(!full_args.contains("pw-456"));
        assert!(!full_args.contains("sec-789"));

        let ok_full = format_tool_result_full(&Ok(json!({
            "status": "ok",
            "authorization": "Bearer hidden",
            "stdout": "full untruncated output"
        })));
        assert!(ok_full.contains("full untruncated output"));
        assert!(ok_full.contains("[REDACTED]"));
        assert!(!ok_full.contains("Bearer hidden"));

        let err_full = format_tool_result_full(&Err("boom: detailed error message".to_string()));
        assert_eq!(err_full, "boom: detailed error message");

        let huge = "x".repeat(MAX_FULL_LOG_CHARS + 500);
        let capped = format_tool_result_full(&Err(huge));
        assert!(capped.ends_with("\n[...truncated at 16KB]"));
    }

    #[test]
    fn sensitive_arg_keys_cover_common_credential_names() {
        for key in [
            "private_key",
            "PRIVATE_KEY",
            "credentials",
            "access_token",
            "refresh_token",
            "cookie",
            "Cookie",
            "passwd",
            "client_secret",
            "api-key",
            "x-api-key",
        ] {
            assert!(is_sensitive_arg_key(key), "expected sensitive key: {key}");
        }
        for key in ["path", "command", "model", "user"] {
            assert!(
                !is_sensitive_arg_key(key),
                "unexpected sensitive key: {key}"
            );
        }
    }

    #[test]
    fn redact_secret_patterns_masks_known_credential_prefixes() {
        for (input, expected) in [
            (
                "token sk-abcdefghijklmnop1234 end",
                "token sk-...[REDACTED] end",
            ),
            ("ghp_ABCDEFGHIJKLMNOP1234", "ghp_...[REDACTED]"),
            ("oc_abcdefghijklmnop1234", "oc_...[REDACTED]"),
            ("glpat-abcdefghijklmnop1234", "glpat-...[REDACTED]"),
            ("xoxb-abcdefghijklmnop1234", "xoxb-...[REDACTED]"),
        ] {
            assert_eq!(redact_secret_patterns(input), expected);
        }

        // Too short to be a credential token.
        assert_eq!(redact_secret_patterns("sk-short"), "sk-short");
        // The prefix must start at a token boundary.
        assert_eq!(
            redact_secret_patterns("task-abcdefghijklmnop"),
            "task-abcdefghijklmnop"
        );
        // Ordinary text is untouched.
        assert_eq!(
            redact_secret_patterns("ordinary output with no secrets"),
            "ordinary output with no secrets"
        );
        // Multi-byte UTF-8 around the secret survives intact.
        assert_eq!(
            redact_secret_patterns("ключ: sk-abcdefghijklmnop1234 — готово"),
            "ключ: sk-...[REDACTED] — готово"
        );
    }

    #[test]
    fn redact_sensitive_json_masks_secret_patterns_inside_strings() {
        let redacted = redact_sensitive_json(&json!({
            "stdout": "using sk-abcdefghijklmnop1234 here",
            "stderr": "fatal: ghp_ABCDEFGHIJKLMNOP1234",
            "nested": ["oc_abcdefghijklmnop1234"],
            "keep": "normal command output",
            "path": "crates/rhm-node/src/server.rs"
        }));

        let rendered = redacted.to_string();
        assert!(rendered.contains("sk-...[REDACTED]"));
        assert!(rendered.contains("ghp_...[REDACTED]"));
        assert!(rendered.contains("oc_...[REDACTED]"));
        assert!(!rendered.contains("abcdefghijklmnop1234"));
        assert!(!rendered.contains("ABCDEFGHIJKLMNOP1234"));
        assert_eq!(redacted["keep"], json!("normal command output"));
        assert_eq!(redacted["path"], json!("crates/rhm-node/src/server.rs"));

        let err_full = format_tool_result_full(&Err(
            "request failed for sk-abcdefghijklmnop1234".to_string()
        ));
        assert_eq!(err_full, "request failed for sk-...[REDACTED]");
    }

    #[test]
    fn dispatch_rpc_emits_tool_call_started_before_tool_call_with_matching_id() {
        let events = Arc::new(Mutex::new(Vec::<NodeEvent>::new()));
        let events_cb = Arc::clone(&events);
        let mut state = AppState::new(NodePolicy::default(), None, true);
        state.on_event = Some(Arc::new(move |ev| {
            events_cb.lock().unwrap().push(ev);
        }));

        let req = request(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "unknown_tool_for_event_test",
                "arguments": {
                    "path": "D:\\MyProjects\\remote-harness-mcp-rs\\Cargo.toml",
                    "api_key": "sk-do-not-leak"
                }
            }
        }));
        let _ = dispatch_rpc(&state, req, None);

        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let started_id = match &recorded[0] {
            NodeEvent::ToolCallStarted {
                call_id,
                tool,
                args_full,
                ..
            } => {
                assert_eq!(tool, "unknown_tool_for_event_test");
                assert!(args_full.contains("Cargo.toml"));
                assert!(!args_full.contains("sk-do-not-leak"));
                *call_id
            }
            other => panic!("expected ToolCallStarted first, got {other:?}"),
        };
        match &recorded[1] {
            NodeEvent::ToolCall {
                call_id,
                tool,
                args_full,
                result_full,
                ok,
                ..
            } => {
                assert_eq!(*call_id, started_id);
                assert_eq!(tool, "unknown_tool_for_event_test");
                assert!(args_full.contains("Cargo.toml"));
                assert!(!args_full.contains("sk-do-not-leak"));
                assert!(!result_full.is_empty());
                assert!(!ok);
            }
            other => panic!("expected ToolCall second, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn start_node_enforces_token_file_auth_on_loopback_unless_no_auth() {
        let dir = TestDir::new();
        let token_path = dir.path().join("loopback.mcp_token");

        let config = NodeConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            no_auth: false,
            funnel: false,
            cloudflare: false,
            token: None,
            token_file: token_path.clone(),
            ..NodeConfig::default()
        };
        let handle = start_node(config, None)
            .await
            .expect("start loopback node with token_file");
        assert_eq!(handle.auth_mode(), "bearer");
        let token = handle
            .bearer_token()
            .expect("bearer token created from token_file")
            .to_string();
        assert!(!token.is_empty());
        assert_eq!(
            fs::read_to_string(&token_path)
                .expect("read token_file")
                .trim(),
            token
        );

        let addr = handle.local_addr();
        let client = reqwest::Client::new();
        let mcp_url = format!("http://{addr}/mcp");
        let ping = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping"
        });

        let unauth = client
            .post(&mcp_url)
            .json(&ping)
            .send()
            .await
            .expect("unauthenticated POST /mcp");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let authed = client
            .post(&mcp_url)
            .bearer_auth(&token)
            .json(&ping)
            .send()
            .await
            .expect("authenticated POST /mcp");
        assert_eq!(authed.status(), StatusCode::OK);

        handle.shutdown().await.expect("shutdown loopback node");
    }

    #[tokio::test]
    async fn start_node_fails_closed_instead_of_starting_without_a_token() {
        // Authentication is enabled, but neither an explicit token nor a
        // token-file path is available. Previously this silently started in
        // `auth_mode = "open"`; it must now be a hard configuration error.
        let config = NodeConfig {
            port: 0,
            no_auth: false,
            token: None,
            token_file: PathBuf::new(),
            ..NodeConfig::default()
        };
        let error = match start_node(config, None).await {
            Ok(_) => panic!("open auth mode must be rejected"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("no bearer token") && message.contains("--no-auth"),
            "unexpected fail-closed error: {message}"
        );
    }

    #[tokio::test]
    async fn clear_logs_control_action_empties_recent_logs() {
        let state = AppState::new(NodePolicy::default(), None, true);
        lock_recent_logs(&state.recent_logs).push_back(json!({
            "call_id": 1,
            "tool": "read_file",
            "ok": true,
        }));
        assert_eq!(lock_recent_logs(&state.recent_logs).len(), 1);

        let resp = dispatch_control_action(&state, json!({ "action": "clear_logs" })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["result"]["cleared"], json!(true));
        assert!(lock_recent_logs(&state.recent_logs).is_empty());

        // Clearing an already-empty log is still a successful no-op.
        let resp = dispatch_control_action(&state, json!({ "action": "clear_logs" })).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(lock_recent_logs(&state.recent_logs).is_empty());
    }

    #[tokio::test]
    async fn local_orchestrator_control_supports_get_list_runs_and_update_harness_validation() {
        let state = AppState::new(NodePolicy::default(), None, true);

        let snap = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "get" }),
        )
        .await
        .expect("op=get succeeds");
        assert!(snap.get("enabled").and_then(Value::as_bool).is_some());
        assert!(snap
            .get("cli_harnesses")
            .and_then(Value::as_array)
            .is_some());
        assert!(snap
            .get("api_endpoints")
            .and_then(Value::as_array)
            .is_some());

        let runs = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "list_runs" }),
        )
        .await
        .expect("op=list_runs succeeds");
        assert!(runs.get("runs").and_then(Value::as_array).is_some());
        assert!(runs.get("count").and_then(Value::as_u64).is_some());

        let missing_id = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "update_harness", "enabled": true }),
        )
        .await;
        assert!(missing_id.is_err());

        let empty_settings = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "update_settings" }),
        )
        .await;
        assert!(empty_settings.is_err());

        let cleared = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "clear_finished" }),
        )
        .await
        .expect("op=clear_finished succeeds");
        assert!(cleared.get("cleared").and_then(Value::as_u64).is_some());
        assert!(cleared.get("runs").and_then(Value::as_array).is_some());

        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "add_custom_harness" }),
        )
        .await
        .is_err());
        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "remove_custom_harness" }),
        )
        .await
        .is_err());
        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "upsert_api_endpoint" }),
        )
        .await
        .is_err());
        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "remove_api_endpoint" }),
        )
        .await
        .is_err());
        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "test_api_endpoint" }),
        )
        .await
        .is_err());
        assert!(handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "fetch_endpoint_models" }),
        )
        .await
        .is_err());

        let unknown_err = handle_local_orchestrator_control(
            &state,
            &json!({ "action": "orchestrator", "op": "nope" }),
        )
        .await
        .expect_err("unknown op errors");
        for expected in [
            "add_custom_harness",
            "remove_custom_harness",
            "upsert_api_endpoint",
            "remove_api_endpoint",
            "test_api_endpoint",
            "fetch_endpoint_models",
            "clear_finished",
        ] {
            assert!(
                unknown_err.contains(expected),
                "unknown-op error missing '{expected}': {unknown_err}"
            );
        }
    }

    #[tokio::test]
    async fn web_login_2fa_reports_token_verified_and_distinct_error_messages() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("secret-token".to_string()),
            false,
        );
        state
            .password_store
            .set_password("my-2fa-pass")
            .expect("enable 2FA");

        let headers = HeaderMap::new();

        // Invalid token -> token_verified: false
        let resp = web_login(
            State(state.clone()),
            headers.clone(),
            Extensions::new(),
            Json(json!({ "token": "wrong" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "invalid token");
        assert_eq!(body["two_factor_required"], true);
        assert_eq!(body["token_verified"], false);

        // Valid token, empty password -> token_verified: true, "2FA password required"
        let resp = web_login(
            State(state.clone()),
            headers.clone(),
            Extensions::new(),
            Json(json!({ "token": "secret-token" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "2FA password required");
        assert_eq!(body["two_factor_required"], true);
        assert_eq!(body["token_verified"], true);

        // Valid token, wrong password -> token_verified: true, "invalid 2FA password"
        let resp = web_login(
            State(state.clone()),
            headers.clone(),
            Extensions::new(),
            Json(json!({ "token": "secret-token", "password": "nope" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"], "invalid 2FA password");
        assert_eq!(body["two_factor_required"], true);
        assert_eq!(body["token_verified"], true);

        // Valid token + valid password -> 200 OK
        let resp = web_login(
            State(state.clone()),
            headers,
            Extensions::new(),
            Json(json!({ "token": "secret-token", "password": "my-2fa-pass" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Rate-limit key ignores spoofed proxy headers when tunnels are not enabled.
        let mut spoofed = HeaderMap::new();
        spoofed.insert("cf-connecting-ip", HeaderValue::from_static("1.2.3.4"));
        spoofed.insert("x-forwarded-for", HeaderValue::from_static("5.6.7.8"));
        spoofed.insert(
            "tailscale-user-login",
            HeaderValue::from_static("evil@example.com"),
        );
        let peer: SocketAddr = "127.0.0.1:54321".parse().expect("socket addr");
        assert_eq!(
            client_rate_limit_key(&state, &spoofed, Some(peer)),
            "127.0.0.1"
        );

        let mut cf_state = state.clone();
        cf_state.trust_cf_headers = true;
        assert_eq!(
            client_rate_limit_key(&cf_state, &spoofed, Some(peer)),
            "1.2.3.4"
        );

        let mut ts_state = state.clone();
        ts_state.trust_tailscale_headers = true;
        assert_eq!(
            client_rate_limit_key(&ts_state, &spoofed, Some(peer)),
            "evil@example.com"
        );

        // Behind Tailscale Funnel the proxy injects the real external client
        // IP; it must be preferred over the shared Tailscale login so distinct
        // clients do not collide in one `127.0.0.1` bucket.
        let mut funnel_headers = spoofed.clone();
        funnel_headers.insert("x-rhm-client-ip", HeaderValue::from_static("198.51.100.7"));
        assert_eq!(
            client_rate_limit_key(&ts_state, &funnel_headers, Some(peer)),
            "198.51.100.7"
        );
        assert_eq!(
            client_rate_limit_key(&cf_state, &funnel_headers, Some(peer)),
            "1.2.3.4",
            "X-Rhm-Client-Ip is only trusted for the Tailscale Funnel integration"
        );

        // A non-loopback peer can never select a proxy-derived bucket, even
        // when the corresponding tunnel integration is enabled.
        let remote_peer: SocketAddr = "203.0.113.9:45678".parse().expect("remote socket addr");
        for configured in [&cf_state, &ts_state] {
            assert_eq!(
                client_rate_limit_key(configured, &funnel_headers, Some(remote_peer)),
                "203.0.113.9",
                "proxy headers from a direct remote peer must be ignored"
            );
        }
        assert_eq!(
            client_rate_limit_key(&state, &funnel_headers, None),
            "direct",
            "missing peer info falls back to a single local bucket"
        );
    }

    #[tokio::test]
    async fn start_node_falls_back_to_next_free_port_when_busy() {
        let busy_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind occupied listener");
        let busy_port = busy_listener
            .local_addr()
            .expect("read occupied local_addr")
            .port();

        let config = NodeConfig {
            host: "127.0.0.1".to_string(),
            port: busy_port,
            no_auth: true,
            funnel: false,
            cloudflare: false,
            token: None,
            token_file: PathBuf::new(),
            ..NodeConfig::default()
        };
        let handle = start_node(config, None)
            .await
            .expect("start node with occupied port falls back to next free port");
        let bound_port = handle.local_addr().port();
        assert_ne!(bound_port, busy_port);
        assert_ne!(bound_port, 0);

        handle.shutdown().await.expect("shutdown fallback node");
        drop(busy_listener);
    }

    #[tokio::test]
    async fn web_state_includes_mcp_endpoint_client_config_and_qr_svg() {
        let policy = NodePolicy {
            server_name: "workstation".to_string(),
            ..Default::default()
        };
        let state = AppState::new(policy, Some("tok-123".to_string()), false);
        state.bound_port.store(18096, Ordering::Relaxed);

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("work.ts.net"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-123"),
        );

        let resp = web_state(
            State(state),
            headers,
            Uri::from_static("/api/web/state"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(
            body["mcp_endpoint"],
            "https://work.ts.net/mcp?token=tok-123"
        );
        let cfg: Value = serde_json::from_str(
            body["client_config_json"]
                .as_str()
                .expect("client_config_json string"),
        )
        .expect("valid client config json");
        assert_eq!(
            cfg["mcpServers"]["workstation"]["url"],
            "https://work.ts.net/mcp"
        );
        assert_eq!(
            cfg["mcpServers"]["workstation"]["headers"]["Authorization"],
            "Bearer tok-123"
        );
        let svg = body["qr_svg"].as_str().expect("qr_svg string");
        assert!(svg.starts_with("<svg "));
        assert!(svg.ends_with("</svg>"));
    }

    fn lock_qr_svg_cache(state: &AppState) -> std::sync::MutexGuard<'_, Vec<(String, String)>> {
        state
            .qr_svg_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn qr_svg_cache_hits_same_url_and_keeps_alternate_urls() {
        let state = AppState::new(NodePolicy::default(), Some("tok-qr".to_string()), false);
        let url_a = "https://a.example/mcp?token=tok-qr";
        let url_b = "https://b.example/mcp?token=tok-qr";

        // The first call renders the QR SVG and caches it keyed by the URL.
        // (Every render embeds a fresh gradient id, so two renders of the
        // same URL differ — only the cache makes the SVG stable across
        // polls.)
        let first = cached_qr_svg(&state, url_a);
        assert!(first.starts_with("<svg "), "qr render must produce an svg");
        {
            let cache = lock_qr_svg_cache(&state);
            assert_eq!(*cache, vec![(url_a.to_string(), first.clone())]);
        }

        // A cache hit must reuse the stored SVG verbatim: poison the entry
        // and confirm the next call returns the poisoned bytes without
        // re-running the QR renderer.
        {
            let mut cache = lock_qr_svg_cache(&state);
            cache.clear();
            cache.push((url_a.to_string(), "<svg>poison</svg>".to_string()));
        }
        assert_eq!(cached_qr_svg(&state, url_a), "<svg>poison</svg>");

        // A different URL renders from scratch and is cached alongside the
        // first slot instead of evicting it.
        let second = cached_qr_svg(&state, url_b);
        assert!(
            second.starts_with("<svg "),
            "url_b must re-render a real svg"
        );
        assert_ne!(second, "<svg>poison</svg>");
        assert_ne!(second, first, "different url must produce a new render");
        {
            let cache = lock_qr_svg_cache(&state);
            assert_eq!(
                *cache,
                vec![
                    (url_a.to_string(), "<svg>poison</svg>".to_string()),
                    (url_b.to_string(), second.clone()),
                ]
            );
        }

        // Switching back hits the retained entry instead of re-rendering,
        // so alternating localhost / Tailscale URLs do not thrash the cache.
        assert_eq!(cached_qr_svg(&state, url_a), "<svg>poison</svg>");

        // The cache is bounded: the least recently used endpoints are
        // evicted once more than QR_SVG_CACHE_LIMIT URLs are seen.
        for idx in 0..QR_SVG_CACHE_LIMIT {
            let url = format!("https://bulk-{idx}.example/mcp");
            assert!(cached_qr_svg(&state, &url).starts_with("<svg "));
        }
        {
            let cache = lock_qr_svg_cache(&state);
            assert_eq!(cache.len(), QR_SVG_CACHE_LIMIT);
            assert!(
                cache
                    .iter()
                    .all(|(url, _)| url.starts_with("https://bulk-")),
                "oldest endpoints must be evicted: {cache:?}"
            );
            assert!(
                cache
                    .iter()
                    .any(|(url, _)| url == "https://bulk-0.example/mcp"),
                "the first bulk URL must be retained while older endpoints are evicted"
            );
        }
    }

    #[tokio::test]
    async fn web_state_slims_logs_while_web_log_detail_serves_full_payloads() {
        let state = AppState::new(
            NodePolicy {
                server_name: "workstation".to_string(),
                ..Default::default()
            },
            Some("tok-web-logs".to_string()),
            false,
        );
        state.bound_port.store(18096, Ordering::Relaxed);

        lock_recent_logs(&state.recent_logs).push_back(json!({
            "call_id": 42u64,
            "tool": "read_file",
            "args_summary": "Cargo.toml",
            "args_full": "{\n  \"path\": \"Cargo.toml\"\n}",
            "result_summary": "142 bytes",
            "result_full": "[package]\nname = \"rhm-node\"",
            "ok": true,
            "elapsed_ms": 3u64,
            "ts_ms": 1_700_000_000_000u64,
        }));

        let uri = Uri::from_static("/api/web/logs/42");

        // Unauthenticated detail requests are rejected before any lookup.
        let resp = web_log_detail(
            State(state.clone()),
            AxumPath("42".to_string()),
            HeaderMap::new(),
            uri,
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("work.ts.net"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-web-logs"),
        );

        // The polling payload keeps only the light log fields.
        let resp = web_state(
            State(state.clone()),
            headers.clone(),
            Uri::from_static("/api/web/state"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
            .await
            .expect("read state body");
        let body: Value = serde_json::from_slice(&bytes).expect("json state body");
        let entry = body["recent_logs"]
            .as_array()
            .expect("recent_logs array")
            .iter()
            .find(|entry| entry["call_id"] == json!(42u64))
            .expect("stored log entry is present in the poll")
            .clone();
        assert!(entry.get("args_full").is_none(), "poll must omit args_full");
        assert!(
            entry.get("result_full").is_none(),
            "poll must omit result_full"
        );
        assert_eq!(entry["has_details"], json!(true));
        assert_eq!(entry["tool"], "read_file");
        assert_eq!(entry["args_summary"], "Cargo.toml");
        assert_eq!(entry["result_summary"], "142 bytes");
        assert_eq!(entry["ok"], json!(true));
        assert_eq!(entry["elapsed_ms"], json!(3u64));
        assert_eq!(entry["ts_ms"], json!(1_700_000_000_000u64));

        // Runs embedded in the poll stay light too, whatever else is
        // registered in the global orchestrator right now.
        for run in body["recent_runs"].as_array().cloned().unwrap_or_default() {
            assert!(
                run.get("full_output").is_none(),
                "poll must omit run full_output"
            );
            for action in run["actions"].as_array().cloned().unwrap_or_default() {
                assert!(
                    action.get("args_full").is_none(),
                    "poll actions must omit args_full"
                );
                assert!(
                    action.get("result_full").is_none(),
                    "poll actions must omit result_full"
                );
            }
        }

        // The on-demand endpoint returns the full stored entry.
        let resp = web_log_detail(
            State(state.clone()),
            AxumPath("42".to_string()),
            headers.clone(),
            Uri::from_static("/api/web/logs/42"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
            .await
            .expect("read log detail body");
        let full: Value = serde_json::from_slice(&bytes).expect("json log detail");
        assert_eq!(full["call_id"], json!(42u64));
        assert_eq!(
            full["args_full"].as_str().expect("args_full string"),
            "{\n  \"path\": \"Cargo.toml\"\n}"
        );
        assert_eq!(
            full["result_full"].as_str().expect("result_full string"),
            "[package]\nname = \"rhm-node\""
        );
        assert_eq!(full["tool"], "read_file");

        // Unknown call_id -> 404, even when authenticated.
        let resp = web_log_detail(
            State(state.clone()),
            AxumPath("424242".to_string()),
            headers.clone(),
            Uri::from_static("/api/web/logs/424242"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn slim_web_run_payload_omits_prompt_and_heavy_action_bodies() {
        let run = rhm_core::orchestrator::runs::SubagentRunSnapshot {
            run_id: "run-slim-unit".to_string(),
            batch_id: None,
            target_id: "target".to_string(),
            target_kind: "api".to_string(),
            model: Some("m1".to_string()),
            role: rhm_core::orchestrator::config::AgentRole::Fast,
            prompt: "SECRET-FULL-PROMPT ".repeat(256),
            prompt_summary: "short summary".to_string(),
            status: rhm_core::orchestrator::runs::RunStatus::Succeeded,
            agent_state: rhm_core::orchestrator::runs::AgentState::Done,
            blocked_reason: None,
            seen: true,
            worktree_path: None,
            worktree_branch: None,
            diff_stat: None,
            changed_files: Vec::new(),
            started_at_unix_ms: 1_700_000_000_000,
            elapsed_ms: 42,
            exit_code: Some(0),
            turns_used: 1,
            output_preview: "preview".to_string(),
            output_chars: 7,
            truncated: false,
            error: None,
        };
        let slim = slim_web_run_entry(&run);
        assert_eq!(slim["prompt_summary"], json!("short summary"));
        assert!(
            slim.get("prompt").is_none(),
            "polling payload must not contain the full prompt"
        );
        assert_eq!(slim["action_count"], json!(0));
        assert_eq!(slim["target_id"], json!("target"));

        let action = rhm_core::orchestrator::runs::RunAction {
            key: "a1".to_string(),
            timestamp: "now".to_string(),
            level: "info".to_string(),
            tool_name: "read_file".to_string(),
            tool_label: "Read file".to_string(),
            args_summary: "Cargo.toml".to_string(),
            args_full: "{\"path\":\"Cargo.toml\"}".repeat(64),
            result_summary: "ok".to_string(),
            result_full: "result body".repeat(128),
            duration_ms: Some(3),
            running: false,
        };
        let slim_action = slim_web_run_action(&action);
        assert!(slim_action.get("args_full").is_none());
        assert!(slim_action.get("result_full").is_none());
        assert_eq!(slim_action["args_summary"], json!("Cargo.toml"));
        assert_eq!(slim_action["duration_ms"], json!(3));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_run_detail_requires_auth_and_serves_dispatched_runs() {
        let _guard = OrchestratorEnabledGuard::acquire();
        let dir = TestDir::new();
        let state = AppState::new(
            NodePolicy {
                workspace: dir.path.clone(),
                read_only: false,
                allow_shell: true,
                ..NodePolicy::default()
            },
            Some("tok-run-detail".to_string()),
            false,
        );

        // Unauthenticated detail requests are rejected before any lookup.
        let resp = web_run_detail(
            State(state.clone()),
            AxumPath("run-x".to_string()),
            HeaderMap::new(),
            Uri::from_static("/api/web/runs/run-x"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let headers = bearer_headers("tok-run-detail");

        // Unknown run id -> 404.
        let resp = web_run_detail(
            State(state.clone()),
            AxumPath("run-does-not-exist".to_string()),
            headers.clone(),
            Uri::from_static("/api/web/runs/run-does-not-exist"),
            Extensions::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Register a real run through the global orchestrator: dispatch to
        // an API endpoint on a closed loopback port fails fast, but the run
        // stays tracked in the ring buffer so the detail endpoint serves it.
        rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
        rhm_core::orchestrator::upsert_api_endpoint(rhm_core::orchestrator::ApiEndpointUpsert {
            id: "web-detail-ep".to_string(),
            name: "Closed loopback port".to_string(),
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: None,
            enabled: true,
            discovered_models: None,
            allowed_models: Vec::new(),
            default_model: Some("m1".to_string()),
            role: rhm_core::orchestrator::config::AgentRole::Fast,
        })
        .expect("upsert loopback test endpoint");

        let dispatch_policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };
        let mut found: Option<(String, Value)> = None;
        for _ in 0..4 {
            let dispatch = rhm_core::orchestrator::global_runtime()
                .handle_dispatch(
                    &dispatch_policy,
                    &json!({
                        "target": "api:web-detail-ep",
                        "prompt": "say hi",
                        "wait": false,
                    }),
                )
                .expect("dispatch test run");
            let run_id = dispatch["runs"][0]["run_id"]
                .as_str()
                .expect("dispatch returns a run id")
                .to_string();

            let resp = web_run_detail(
                State(state.clone()),
                AxumPath(run_id.clone()),
                headers.clone(),
                Uri::from_static("/api/web/runs/run-x"),
                Extensions::new(),
            )
            .await;
            if resp.status() == StatusCode::NOT_FOUND {
                // A concurrently running test cleared the finished run
                // between dispatch and lookup; re-dispatch and retry.
                continue;
            }
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
                .await
                .expect("read run detail body");
            let detail: Value = serde_json::from_slice(&bytes).expect("json run detail");
            found = Some((run_id, detail));
            break;
        }
        rhm_core::orchestrator::delete_api_endpoint("web-detail-ep")
            .expect("remove loopback test endpoint");

        let (run_id, detail) = found.expect("run detail must be served while the run is tracked");
        assert_eq!(detail["run_id"].as_str(), Some(run_id.as_str()));
        assert!(
            detail.get("full_output").is_some(),
            "detail embeds full_output"
        );
        assert!(detail["actions"].is_array(), "detail embeds full actions");
        assert!(detail["action_count"].is_u64());
        assert!(
            detail.get("prompt").is_some_and(Value::is_string),
            "detail keeps the full prompt"
        );
    }

    #[tokio::test]
    async fn mcp_lease_mode_blocks_mutating_tools_with_is_error_and_allows_scoped_lease() {
        let _guard = OrchestratorEnabledGuard::acquire();
        let dir = TestDir::new();
        fs::create_dir_all(dir.path.join("sub")).unwrap();
        fs::write(dir.path.join("sub/existing.txt"), "hello").unwrap();

        let state = AppState::new(
            NodePolicy {
                workspace: dir.path.clone(),
                read_only: false,
                allow_shell: true,
                ..NodePolicy::default()
            },
            None,
            true,
        );

        rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
        let ctrl_res = handle_local_orchestrator_control(
            &state,
            &json!({
                "action": "orchestrator",
                "op": "update_settings",
                "enforcement_mode": "lease"
            }),
        )
        .await
        .expect("switch enforcement_mode to lease via control");
        assert_eq!(ctrl_res["enforcement_mode"], "lease");

        // Direct mutating tools without lease_id return isError: true with ORCHESTRATOR_LEASE_REQUIRED.
        for (tool, args) in [
            (
                "write_file",
                json!({ "path": "sub/new.txt", "content": "x" }),
            ),
            (
                "edit_file",
                json!({ "path": "sub/existing.txt", "old_string": "hello", "new_string": "world" }),
            ),
            (
                "batch_edit",
                json!({ "ops": [{ "op": "write", "path": "sub/b.txt", "content": "y" }] }),
            ),
            ("bash_exec", json!({ "command": "echo hi" })),
            ("run_job", json!({ "command": "echo hi" })),
        ] {
            let res = call_tool_rpc(&state, tool, args);
            assert_eq!(res["isError"], true, "{tool} should return isError: true");
            let text = res["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                text.contains("ORCHESTRATOR_LEASE_REQUIRED"),
                "{tool} error text missing ORCHESTRATOR_LEASE_REQUIRED: {text}"
            );
        }

        // Read-only tools stay unblocked in lease mode.
        let read_res = call_tool_rpc(&state, "read_file", json!({ "path": "sub/existing.txt" }));
        assert_eq!(read_res["isError"], false, "{read_res}");
        let list_res = call_tool_rpc(&state, "list_dir", json!({}));
        assert_eq!(list_res["isError"], false, "{list_res}");

        // Mint a scoped lease via MCP orchestrator_lease tool.
        let created = call_tool_rpc(
            &state,
            "orchestrator_lease",
            json!({
                "action": "create",
                "label": "mcp-subagent",
                "scope_paths": ["sub"],
                "allow_shell": false,
                "ttl_sec": 300
            }),
        );
        assert_eq!(created["isError"], false, "{created}");
        let created_payload: Value =
            serde_json::from_str(created["content"][0]["text"].as_str().unwrap()).unwrap();
        let lease_id = created_payload["lease"]["lease_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Scoped write succeeds via MCP.
        let ok_write = call_tool_rpc(
            &state,
            "write_file",
            json!({ "path": "sub/new.txt", "content": "leased", "lease_id": lease_id }),
        );
        assert_eq!(ok_write["isError"], false, "{ok_write}");
        assert_eq!(
            fs::read_to_string(dir.path.join("sub/new.txt")).unwrap(),
            "leased"
        );

        // Out-of-scope write fails with isError: true.
        let bad_write = call_tool_rpc(
            &state,
            "write_file",
            json!({ "path": "outside.txt", "content": "nope", "lease_id": lease_id }),
        );
        assert_eq!(bad_write["isError"], true, "{bad_write}");

        // Audit summary preserves lease_id cleanly while redacting secrets.
        let summary = summarize_tool_args(&json!({
            "path": "sub/new.txt",
            "lease_id": lease_id,
            "api_key": "sk-secret-value-12345"
        }));
        assert!(summary.contains(&format!("lease_id=\"{lease_id}\"")));
        assert!(!summary.contains("sk-secret-value-12345"));

        // Switch back to advisory via control endpoint.
        let adv_res = handle_local_orchestrator_control(
            &state,
            &json!({
                "action": "orchestrator",
                "op": "update_settings",
                "enforcement_mode": "advisory"
            }),
        )
        .await
        .expect("switch back to advisory");
        assert_eq!(adv_res["enforcement_mode"], "advisory");

        // SEC-04: privileged orchestrator_config mutations over remote MCP must be blocked.
        let mcp_lease = call_tool_rpc(
            &state,
            "orchestrator_config",
            json!({ "action": "update_settings", "enforcement_mode": "lease" }),
        );
        assert_eq!(mcp_lease["isError"], true, "{mcp_lease}");
        assert!(
            mcp_lease["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("orchestrator_config_protected"),
            "expected orchestrator_config_protected error: {mcp_lease}"
        );

        // Local operator surface can switch back to lease mode and block unleased writes.
        let local_lease = handle_local_orchestrator_control(
            &state,
            &json!({
                "action": "orchestrator",
                "op": "update_settings",
                "enforcement_mode": "lease"
            }),
        )
        .await
        .expect("switch to lease via local control");
        assert_eq!(local_lease["enforcement_mode"], "lease");

        let blocked_again = call_tool_rpc(
            &state,
            "write_file",
            json!({ "path": "sub/blocked_again.txt", "content": "nope" }),
        );
        assert_eq!(blocked_again["isError"], true, "{blocked_again}");

        let local_adv = handle_local_orchestrator_control(
            &state,
            &json!({
                "action": "orchestrator",
                "op": "update_settings",
                "enforcement_mode": "advisory"
            }),
        )
        .await
        .expect("switch back to advisory via local control");
        assert_eq!(local_adv["enforcement_mode"], "advisory");

        let unblocked = call_tool_rpc(
            &state,
            "write_file",
            json!({ "path": "sub/unblocked.txt", "content": "ok" }),
        );
        assert_eq!(unblocked["isError"], false, "{unblocked}");
    }

    // -----------------------------------------------------------------------
    // SEC-02 / SEC-03: strict origin gate, loopback-only local control,
    // health redaction, Secure cookies and share XSS isolation.
    // -----------------------------------------------------------------------

    fn loopback_connect_info() -> ConnectInfo<SocketAddr> {
        ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)))
    }

    fn remote_connect_info() -> ConnectInfo<SocketAddr> {
        ConnectInfo(SocketAddr::from(([203, 0, 113, 50], 44444)))
    }

    fn extensions_with(info: ConnectInfo<SocketAddr>) -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(info);
        extensions
    }

    async fn spawn_test_server(state: AppState) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("test listener addr");
        let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    }

    /// Send a raw HTTP/1.1 request so tests control every header byte, and
    /// return `(status, headers, body)`. Every request carries
    /// `Connection: close`, so the server ends the exchange and the read
    /// side sees EOF once the response is complete.
    async fn raw_http(addr: SocketAddr, request: &str) -> (StatusCode, HeaderMap, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect for raw http");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write raw request");
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("read raw response");
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or_default();
        let mut headers = HeaderMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.trim().as_bytes()),
                    HeaderValue::from_str(value.trim()),
                ) {
                    headers.insert(name, value);
                }
            }
        }
        (
            StatusCode::from_u16(status)
                .unwrap_or_else(|error| panic!("invalid status line ({error:?}): {text:?}")),
            headers,
            body.to_string(),
        )
    }

    fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|value| value.to_str().ok())
    }

    #[test]
    fn origin_is_allowed_matches_only_host_loopback_and_public_url() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let headers = HeaderMap::new();

        // Same-port loopback aliases are interchangeable (localhost vs
        // 127.0.0.1 vs [::1]); host case is normalized.
        assert!(origin_is_allowed(
            &state,
            "http://127.0.0.1:18096",
            Some("localhost:18096"),
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "http://localhost:18096",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "http://LOCALHOST:18096",
            Some("localhost:18096"),
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "http://[::1]:18096",
            Some("localhost:18096"),
            &headers
        ));

        // Cross-port loopback is rejected: a page on localhost:3000 must not
        // drive the node listening on 127.0.0.1:18096.
        assert!(!origin_is_allowed(
            &state,
            "http://127.0.0.1:3000",
            Some("localhost:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "http://[::1]:3000",
            Some("127.0.0.1:18096"),
            &headers
        ));

        // Loopback scheme must match the active session scheme.
        assert!(!origin_is_allowed(
            &state,
            "https://127.0.0.1:18096",
            Some("localhost:18096"),
            &headers
        ));

        // Default-port normalization: no explicit port means 80 for http.
        assert!(origin_is_allowed(
            &state,
            "http://127.0.0.1",
            Some("localhost"),
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "http://127.0.0.1:80",
            Some("localhost"),
            &headers
        ));

        // DNS rebinding: Origin and Host can agree on an attacker-controlled
        // non-loopback name that resolves to 127.0.0.1. With no public_url
        // there is nothing that authorizes this pair, so reject it.
        assert!(!origin_is_allowed(
            &state,
            "http://evil.example:18096",
            Some("evil.example:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "https://evil.example",
            Some("evil.example"),
            &headers
        ));

        // Cross-origin names and ports are rejected for non-loopback hosts.
        assert!(!origin_is_allowed(
            &state,
            "https://evil.example",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "http://127.0.0.1:18096",
            Some("evil.example"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "http://example.com:8080",
            Some("example.com:18096"),
            &headers
        ));

        // Bogus origin values never match anything.
        assert!(!origin_is_allowed(
            &state,
            "null",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "chrome-extension://abcdef",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "https://evil.example",
            None,
            &headers
        ));

        // The advertised public tunnel URL is trusted only on an exact scheme,
        // host and effective-port match.
        *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
        assert!(origin_is_allowed(
            &state,
            "https://demo.trycloudflare.com",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "https://demo.trycloudflare.com:443",
            None,
            &headers
        ));
        assert!(origin_is_allowed(
            &state,
            "https://demo.trycloudflare.com",
            None,
            &headers
        ));
        // Scheme mismatch against public_url (http resolves to port 80, the
        // public URL is https/443).
        assert!(!origin_is_allowed(
            &state,
            "http://demo.trycloudflare.com",
            Some("127.0.0.1:18096"),
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "https://demo.trycloudflare.com:444",
            None,
            &headers
        ));
        assert!(!origin_is_allowed(
            &state,
            "https://other.example",
            Some("127.0.0.1:18096"),
            &headers
        ));
        // Even when Origin == Host, a non-loopback pair that is not the
        // advertised public URL stays rejected.
        assert!(!origin_is_allowed(
            &state,
            "https://evil.example",
            Some("evil.example"),
            &headers
        ));
    }

    #[tokio::test]
    async fn strict_origin_gate_rejects_cross_origin_and_allows_originless_requests() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-origin-1".to_string()),
            false,
        );
        let addr = spawn_test_server(state).await;
        let client = reqwest::Client::new();

        // Cross-origin browser requests are refused before auth or handlers.
        let mcp = client
            .get(format!("http://{addr}/mcp"))
            .header(header::ACCEPT, "text/html,*/*")
            .header("origin", "https://evil.example")
            .bearer_auth("tok-origin-1")
            .send()
            .await
            .expect("evil GET /mcp");
        assert_eq!(mcp.status(), StatusCode::FORBIDDEN);
        assert!(mcp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());

        let web = client
            .get(format!("http://{addr}/api/web/state"))
            .header("origin", "https://evil.example")
            .bearer_auth("tok-origin-1")
            .send()
            .await
            .expect("evil GET /api/web/state");
        assert_eq!(web.status(), StatusCode::FORBIDDEN);
        assert!(web
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());

        let control = client
            .post(format!("http://{addr}/local/control"))
            .header("origin", "https://evil.example")
            .bearer_auth("tok-origin-1")
            .json(&json!({ "action": "status" }))
            .send()
            .await
            .expect("evil POST /local/control");
        assert_eq!(control.status(), StatusCode::FORBIDDEN);
        assert!(control
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());

        // Same-origin browser requests pass with a scoped CORS echo.
        let same_origin = format!("http://{addr}");
        let same = client
            .get(format!("http://{addr}/mcp"))
            .header(header::ACCEPT, "text/html,*/*")
            .header("origin", &same_origin)
            .bearer_auth("tok-origin-1")
            .send()
            .await
            .expect("same-origin GET /mcp");
        assert_eq!(same.status(), StatusCode::OK);
        assert_eq!(
            same.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some(same_origin.as_str())
        );
        assert_eq!(
            same.headers()
                .get(header::VARY)
                .and_then(|value| value.to_str().ok()),
            Some("Origin")
        );

        // Origin-less CLI/curl/desktop-client requests pass straight through.
        let plain = client
            .get(format!("http://{addr}/mcp"))
            .header(header::ACCEPT, "text/html,*/*")
            .bearer_auth("tok-origin-1")
            .send()
            .await
            .expect("origin-less GET /mcp");
        assert_eq!(plain.status(), StatusCode::OK);
        assert!(plain
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());

        let local = client
            .post(format!("http://{addr}/local/control"))
            .bearer_auth("tok-origin-1")
            .json(&json!({ "action": "status" }))
            .send()
            .await
            .expect("origin-less POST /local/control");
        assert_eq!(local.status(), StatusCode::OK);
        let body: Value = local.json().await.expect("local control body");
        assert_eq!(body["ok"], json!(true), "{body}");
    }

    #[tokio::test]
    async fn cors_preflight_answers_allowed_origins_and_rejects_others() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-preflight-1".to_string()),
            false,
        );
        let addr = spawn_test_server(state).await;
        let client = reqwest::Client::new();

        let same_origin = format!("http://{addr}");
        let preflight = client
            .request(Method::OPTIONS, format!("http://{addr}/mcp"))
            .header("origin", &same_origin)
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization, content-type",
            )
            .send()
            .await
            .expect("same-origin preflight OPTIONS /mcp");
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some(same_origin.as_str())
        );
        assert_eq!(
            preflight
                .headers()
                .get(header::VARY)
                .and_then(|value| value.to_str().ok()),
            Some("Origin")
        );
        assert!(preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|methods| methods.contains("POST")));
        assert_eq!(
            preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .and_then(|value| value.to_str().ok()),
            Some("authorization, content-type")
        );

        let evil = client
            .request(Method::OPTIONS, format!("http://{addr}/mcp"))
            .header("origin", "https://evil.example")
            .header("access-control-request-method", "POST")
            .send()
            .await
            .expect("cross-origin preflight OPTIONS /mcp");
        assert_eq!(evil.status(), StatusCode::FORBIDDEN);
        assert!(evil
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
    }

    #[tokio::test]
    async fn local_control_requires_loopback_peer_and_origin_free_headers() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-local-1".to_string()),
            false,
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-local-1"),
        );

        // Loopback peer + no Origin + loopback Host -> allowed.
        let resp = local_control(
            State(state.clone()),
            headers.clone(),
            extensions_with(loopback_connect_info()),
            Json(json!({ "action": "clear_logs" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Non-loopback peer -> forbidden.
        let resp = local_control(
            State(state.clone()),
            headers.clone(),
            extensions_with(remote_connect_info()),
            Json(json!({ "action": "clear_logs" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("read body");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(
            body["error"],
            "local control requires direct loopback access"
        );

        // Any Origin header (even a same-origin one) disqualifies browsers.
        let mut with_origin = headers.clone();
        with_origin.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:18096"),
        );
        let resp = local_control(
            State(state.clone()),
            with_origin,
            extensions_with(loopback_connect_info()),
            Json(json!({ "action": "clear_logs" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Non-loopback Host (proxy/tunnel front) -> forbidden.
        let mut forwarded_host = headers;
        forwarded_host.insert(header::HOST, HeaderValue::from_static("demo.example.com"));
        let resp = local_control(
            State(state),
            forwarded_host,
            extensions_with(loopback_connect_info()),
            Json(json!({ "action": "clear_logs" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn local_control_skips_two_factor_but_mcp_routes_require_it() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-2fa-local".to_string()),
            false,
        );
        state
            .password_store
            .set_password("pw-2fa")
            .expect("enable 2FA");
        assert!(state.password_store.is_enabled());
        let addr = spawn_test_server(state).await;
        let client = reqwest::Client::new();

        // Local CLI/TUI flow: bearer token alone is enough on /local/control.
        let resp = client
            .post(format!("http://{addr}/local/control"))
            .bearer_auth("tok-2fa-local")
            .json(&json!({ "action": "clear_logs" }))
            .send()
            .await
            .expect("POST /local/control with token only");
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.expect("local control body");
        assert_eq!(body["ok"], json!(true), "{body}");

        // MCP routes with the same token still demand the 2FA password.
        let resp = client
            .post(format!("http://{addr}/messages"))
            .bearer_auth("tok-2fa-local")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .send()
            .await
            .expect("POST /messages with token only");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body: Value = resp.json().await.expect("messages body");
        assert_eq!(body["two_factor_required"], json!(true), "{body}");
    }

    async fn health_body(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
            .await
            .expect("read health body");
        serde_json::from_slice(&bytes).expect("health json body")
    }

    fn assert_minimal_health(payload: &Value) {
        let object = payload.as_object().expect("health object");
        assert_eq!(payload["status"], json!("ok"));
        assert_eq!(payload["ok"], json!(true));
        assert!(payload["version"].as_str().is_some());
        for leaked in [
            "workspace",
            "public_url",
            "server",
            "server_name",
            "name",
            "orchestrator",
        ] {
            assert!(
                !object.contains_key(leaked),
                "minimal health must omit '{leaked}': {payload}"
            );
        }
    }

    fn assert_full_health(payload: &Value) {
        assert!(payload.get("workspace").is_some_and(Value::is_string));
        assert!(payload.get("server_name").is_some());
        assert!(payload.get("orchestrator").is_some());
        assert!(payload.get("public_url").is_some());
    }

    #[tokio::test]
    async fn non_browser_root_uses_the_same_health_redaction_as_health() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-root-health".to_string()),
            false,
        );

        // External unauthenticated `GET /` gets the same minimal payload as
        // `/health`; it must not expose the full server/workspace payload just
        // because the caller is not a browser.
        let mut external = HeaderMap::new();
        external.insert(header::HOST, HeaderValue::from_static("demo.example.com"));
        let resp = root_handler(
            State(state.clone()),
            external.clone(),
            Uri::from_static("/"),
            Query(HashMap::new()),
            extensions_with(remote_connect_info()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_minimal_health(&health_body(resp).await);

        // A direct loopback probe still receives the full payload.
        let mut loopback = HeaderMap::new();
        loopback.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        let resp = root_handler(
            State(state.clone()),
            loopback.clone(),
            Uri::from_static("/"),
            Query(HashMap::new()),
            extensions_with(loopback_connect_info()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_full_health(&health_body(resp).await);

        // Authenticated external `GET /` (bearer or web cookie) also gets the
        // full payload, matching `/health`.
        let mut authorized = external;
        authorized.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-root-health"),
        );
        let resp = root_handler(
            State(state),
            authorized,
            Uri::from_static("/"),
            Query(HashMap::new()),
            extensions_with(remote_connect_info()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_full_health(&health_body(resp).await);
    }

    #[test]
    fn web_app_responses_set_hardening_headers() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let response = web_app_response(&state, &HeaderMap::new(), &HashMap::new(), false);
        assert_eq!(response.status(), StatusCode::OK);

        let csp = header_str(response.headers(), "content-security-policy")
            .expect("CSP header on Web UI responses");
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert!(
            csp.contains("'unsafe-inline'"),
            "existing inline scripts/styles must keep working: {csp}"
        );
        assert_eq!(
            header_str(response.headers(), "x-frame-options"),
            Some("DENY")
        );
        assert_eq!(
            header_str(response.headers(), "x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(
            header_str(response.headers(), header::CACHE_CONTROL.as_str()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn health_redacts_sensitive_fields_for_unauthenticated_external_requests() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-health-1".to_string()),
            false,
        );

        let mut external_headers = HeaderMap::new();
        external_headers.insert(header::HOST, HeaderValue::from_static("demo.example.com"));

        // Non-loopback peer without credentials -> minimal payload.
        let payload = health_body(
            health(
                State(state.clone()),
                external_headers.clone(),
                Uri::from_static("/health"),
                extensions_with(remote_connect_info()),
            )
            .await,
        )
        .await;
        assert_minimal_health(&payload);

        // Direct loopback peer without Origin -> full payload.
        let mut loopback_headers = HeaderMap::new();
        loopback_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        let payload = health_body(
            health(
                State(state.clone()),
                loopback_headers.clone(),
                Uri::from_static("/health"),
                extensions_with(loopback_connect_info()),
            )
            .await,
        )
        .await;
        assert_full_health(&payload);

        // Loopback peer with a browser Origin header -> minimal payload; a
        // web page must not be able to read the full health payload just by
        // reaching the node over the loopback interface.
        let mut browser_loopback = loopback_headers.clone();
        browser_loopback.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:18096"),
        );
        let payload = health_body(
            health(
                State(state.clone()),
                browser_loopback.clone(),
                Uri::from_static("/health"),
                extensions_with(loopback_connect_info()),
            )
            .await,
        )
        .await;
        assert_minimal_health(&payload);

        // An authenticated browser-originated loopback request still gets the
        // full payload.
        let mut authenticated_browser = browser_loopback;
        authenticated_browser.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-health-1"),
        );
        let payload = health_body(
            health(
                State(state.clone()),
                authenticated_browser,
                Uri::from_static("/health"),
                extensions_with(loopback_connect_info()),
            )
            .await,
        )
        .await;
        assert_full_health(&payload);

        // Non-loopback peer with a valid bearer token -> full payload.
        let mut authorized = external_headers.clone();
        authorized.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer tok-health-1"),
        );
        let payload = health_body(
            health(
                State(state.clone()),
                authorized,
                Uri::from_static("/health"),
                extensions_with(remote_connect_info()),
            )
            .await,
        )
        .await;
        assert_full_health(&payload);

        // Non-loopback peer with a valid web session cookie -> full payload.
        let sid = state.web_sessions.create();
        let mut cookied = external_headers.clone();
        cookied.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("{WEB_SESSION_COOKIE_NAME}={sid}"))
                .expect("cookie header"),
        );
        let payload = health_body(
            health(
                State(state.clone()),
                cookied,
                Uri::from_static("/health"),
                extensions_with(remote_connect_info()),
            )
            .await,
        )
        .await;
        assert_full_health(&payload);

        // Proxied loopback peer (forwarding headers present) -> minimal payload.
        let mut forwarded = HeaderMap::new();
        forwarded.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        forwarded.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("198.51.100.7"),
        );
        let payload = health_body(
            health(
                State(state),
                forwarded,
                Uri::from_static("/health"),
                extensions_with(loopback_connect_info()),
            )
            .await,
        )
        .await;
        assert_minimal_health(&payload);
    }

    #[tokio::test]
    async fn health_redaction_is_wired_into_the_served_router() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-health-2".to_string()),
            false,
        );
        let addr = spawn_test_server(state).await;

        // Loopback TCP peer but a non-loopback Host: external from /health's
        // point of view, so only the minimal payload is served.
        let (status, headers, body) = raw_http(
            addr,
            "GET /health HTTP/1.1\r\nHost: demo.example.com\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_str(&headers, header::CONTENT_TYPE.as_str()),
            Some("application/json")
        );
        let payload: Value = serde_json::from_str(&body).expect("health json");
        assert_minimal_health(&payload);

        // Direct loopback Host gets the full payload.
        let (status, _headers, body) = raw_http(
            addr,
            &format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload: Value = serde_json::from_str(&body).expect("health json");
        assert_full_health(&payload);

        // A loopback TCP peer that also sends a browser Origin is treated as a
        // browser request and receives only the minimal payload.
        let (status, _headers, body) = raw_http(
            addr,
            &format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
                port = addr.port()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let payload: Value = serde_json::from_str(&body).expect("health json");
        assert_minimal_health(&payload);
    }

    fn set_cookie_str(resp: &Response) -> &str {
        resp.headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .expect("Set-Cookie header")
    }

    #[test]
    fn strict_header_auth_does_not_mint_web_session_from_query_token() {
        let token = "tok-strict-web";
        let strict = AppState::new(NodePolicy::default(), Some(token.to_string()), false)
            .with_strict_header_auth(true);

        let mut params = HashMap::new();
        params.insert("token".to_string(), token.to_string());
        let resp = web_app_response(&strict, &HeaderMap::new(), &params, false);
        assert!(
            resp.headers().get(header::SET_COOKIE).is_none(),
            "strict mode must not turn ?token= into a web session"
        );

        let mut headers = bearer_headers(token);
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        let resp = web_app_response(&strict, &headers, &HashMap::new(), false);
        assert!(
            set_cookie_str(&resp).starts_with("rhm_web_session="),
            "Authorization: Bearer must still mint a web session in strict mode"
        );
    }

    #[tokio::test]
    async fn web_login_mints_secure_cookies_only_over_https() {
        let state = AppState::new(
            NodePolicy::default(),
            Some("tok-secure-1".to_string()),
            false,
        );
        let mut proxied = HeaderMap::new();
        proxied.insert("x-forwarded-proto", HeaderValue::from_static("https"));

        // Plain HTTP loopback: session cookie without the Secure attribute.
        let resp = web_login(
            State(state.clone()),
            HeaderMap::new(),
            Extensions::new(),
            Json(json!({ "token": "tok-secure-1" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = set_cookie_str(&resp);
        assert!(cookie.starts_with("rhm_web_session="), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        assert!(cookie.contains("SameSite=Strict"), "{cookie}");
        assert!(!cookie.contains("Secure"), "{cookie}");

        // x-forwarded-proto: https -> Secure.
        let resp = web_login(
            State(state.clone()),
            proxied.clone(),
            Extensions::new(),
            Json(json!({ "token": "tok-secure-1" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie_str(&resp).contains("; Secure"));

        // An https:// public_url also upgrades the cookie for proxied/non-direct
        // sessions.
        *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
        let resp = web_login(
            State(state.clone()),
            HeaderMap::new(),
            Extensions::new(),
            Json(json!({ "token": "tok-secure-1" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie_str(&resp).contains("; Secure"));

        // A direct plain-HTTP loopback session must not receive `Secure` just
        // because an https tunnel URL is advertised; otherwise the browser
        // would discard the cookie.
        let mut local_headers = HeaderMap::new();
        local_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        let resp = web_login(
            State(state.clone()),
            local_headers.clone(),
            Extensions::new(),
            Json(json!({ "token": "tok-secure-1" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            !set_cookie_str(&resp).contains("Secure"),
            "direct loopback over plain HTTP must not set Secure"
        );

        // The same loopback Host behind a TLS-terminating proxy does.
        local_headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let resp = web_login(
            State(state.clone()),
            local_headers,
            Extensions::new(),
            Json(json!({ "token": "tok-secure-1" })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie_str(&resp).contains("; Secure"));

        // Drop the advertised tunnel URL again: plain HTTP must not send
        // `Secure` (a plain-HTTP client would drop the cookie entirely).
        *lock_public_url(&state.public_url) = None;

        // The browser landing (web_app_response) follows the same rule.
        let mut params = HashMap::new();
        params.insert("token".to_string(), "tok-secure-1".to_string());
        let resp = web_app_response(&state, &proxied, &params, false);
        assert!(
            set_cookie_str(&resp).contains("; Secure"),
            "landing cookie must be Secure over https"
        );

        // Logout clears the cookie with the same scheme decision.
        let resp = web_logout(State(state.clone()), proxied).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = set_cookie_str(&resp);
        assert!(cookie.starts_with("rhm_web_session=;"), "{cookie}");
        assert!(cookie.contains("; Secure"), "{cookie}");

        let resp = web_logout(State(state), HeaderMap::new()).await;
        let cookie = set_cookie_str(&resp);
        assert!(!cookie.contains("Secure"), "{cookie}");
    }

    #[tokio::test]
    async fn share_responses_isolate_active_content() {
        let dir = TestDir::new();
        fs::write(dir.path.join("page.html"), "<html><body>xss</body></html>").expect("write html");
        fs::write(
            dir.path.join("icon.svg"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        )
        .expect("write svg");
        fs::write(dir.path.join("notes.txt"), "plain text\n").expect("write txt");
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        for (file, active) in [
            ("page.html", true),
            ("icon.svg", true),
            ("notes.txt", false),
        ] {
            let name = format!(
                "sec-{}-{}-{}",
                file.replace('.', "-"),
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let published = rhm_core::shares::share_file(
                &policy,
                &json!({
                    "path": dir.path.join(file).to_string_lossy(),
                    "name": name
                }),
            )
            .expect("publish share");
            let slug = published["slug"].as_str().expect("slug").to_string();

            // Axum route: /share/{slug}/{filename} serves the shared file.
            let request_path = format!("/share/{slug}/{file}");
            let resp = serve_public_share(&slug, &request_path).await;
            assert_eq!(resp.status(), StatusCode::OK, "{file}");
            let headers = resp.headers().clone();
            assert_eq!(
                header_str(&headers, "x-content-type-options"),
                Some("nosniff"),
                "{file}"
            );
            assert_eq!(
                header_str(&headers, "content-security-policy"),
                Some("sandbox"),
                "{file}"
            );
            if active {
                assert_eq!(
                    header_str(&headers, header::CONTENT_DISPOSITION.as_str()),
                    Some("attachment"),
                    "{file} must be forced to download"
                );
            } else {
                assert!(
                    headers.get(header::CONTENT_DISPOSITION).is_none(),
                    "{file} must stay inline"
                );
            }

            // The standalone TCP share server is implemented in
            // `rhm_core::shares` and is covered there; this test only owns the
            // Axum `/share/*` response emitted by this server.
            rhm_core::shares::unshare(&policy, name.as_str()).expect("revoke test share");
        }
    }

    #[tokio::test]
    async fn streamable_rpc_sse_emits_keep_alive_comments_and_final_message() {
        let resp = streamable_rpc_sse_response(
            Some(json!(1)),
            Some("sess-keepalive-1"),
            Duration::from_millis(25),
            async {
                tokio::time::sleep(Duration::from_millis(95)).await;
                Some("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}".to_string())
            },
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(resp.headers(), header::CONTENT_TYPE.as_str()),
            Some("text/event-stream")
        );
        assert_eq!(
            header_str(resp.headers(), header::CACHE_CONTROL.as_str()),
            Some("no-cache")
        );
        assert_eq!(header_str(resp.headers(), "x-accel-buffering"), Some("no"));
        assert_eq!(
            header_str(resp.headers(), MCP_SESSION_HEADER),
            Some("sess-keepalive-1")
        );
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());

        let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("read streamable SSE body");
        let body = String::from_utf8(body_bytes.to_vec()).expect("utf8 SSE body");

        let keep_alives = body.matches(": keep-alive\n\n").count();
        assert!(
            keep_alives >= 2,
            "expected at least 2 SSE keep-alive comments, got {keep_alives}: {body:?}"
        );

        let msg_frame =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        let first_keepalive_pos = body.find(": keep-alive\n\n").expect("keep-alive frame");
        let msg_pos = body.find(msg_frame).expect("final message frame");
        assert!(
            first_keepalive_pos < msg_pos,
            "keep-alive comments must precede the final JSON-RPC message frame: {body:?}"
        );
        assert!(
            body.ends_with(msg_frame),
            "stream must close cleanly right after the JSON-RPC message frame: {body:?}"
        );
    }

    #[tokio::test]
    async fn post_mcp_upgrades_tools_call_to_sse_for_event_stream_clients_and_preserves_json_fallback(
    ) {
        let dir = TestDir::new();
        fs::write(dir.path.join("hello.txt"), "world").expect("write test file");
        let state = test_state(dir.path());
        let addr = spawn_test_server(state).await;
        let mcp_url = format!("http://{addr}/mcp");
        let client = reqwest::Client::new();

        // Non-`tools/call` methods (`initialize`, `tools/list`, `ping`) keep
        // returning `application/json` even when `Accept` includes `text/event-stream`.
        let init_resp = client
            .post(&mcp_url)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "streamable-test", "version": "1.0" }
                }
            }))
            .send()
            .await
            .expect("POST /mcp initialize");
        assert_eq!(init_resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(init_resp.headers(), header::CONTENT_TYPE.as_str()),
            Some("application/json")
        );
        let session_id = header_str(init_resp.headers(), MCP_SESSION_HEADER)
            .expect("Mcp-Session-Id from initialize")
            .to_string();

        let ping_resp = client
            .post(&mcp_url)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(MCP_SESSION_HEADER, &session_id)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "ping"
            }))
            .send()
            .await
            .expect("POST /mcp ping");
        assert_eq!(ping_resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(ping_resp.headers(), header::CONTENT_TYPE.as_str()),
            Some("application/json")
        );

        // `tools/call` with `Accept: application/json, text/event-stream` (and
        // even `Accept-Encoding: gzip`) upgrades to uncompressed `text/event-stream`
        // and preserves `Mcp-Session-Id`.
        let sse_call_resp = client
            .post(&mcp_url)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(MCP_SESSION_HEADER, &session_id)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "fs_list", "arguments": { "path": "." } }
            }))
            .send()
            .await
            .expect("POST /mcp tools/call SSE");
        assert_eq!(sse_call_resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(sse_call_resp.headers(), header::CONTENT_TYPE.as_str()),
            Some("text/event-stream")
        );
        assert_eq!(
            header_str(sse_call_resp.headers(), header::CACHE_CONTROL.as_str()),
            Some("no-cache")
        );
        assert_eq!(
            header_str(sse_call_resp.headers(), "x-accel-buffering"),
            Some("no")
        );
        assert_eq!(
            header_str(sse_call_resp.headers(), MCP_SESSION_HEADER),
            Some(session_id.as_str())
        );
        assert!(
            sse_call_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_none(),
            "SSE responses must never be gzip-compressed"
        );
        let sse_body = sse_call_resp.text().await.expect("SSE tools/call body");
        let data_line = sse_body
            .strip_prefix("event: message\ndata: ")
            .and_then(|rest| rest.strip_suffix("\n\n"))
            .unwrap_or_else(|| panic!("unexpected Streamable HTTP SSE framing: {sse_body:?}"));
        let rpc_json: Value = serde_json::from_str(data_line).expect("JSON-RPC payload in SSE");
        assert_eq!(rpc_json["jsonrpc"], json!("2.0"));
        assert_eq!(rpc_json["id"], json!(3));
        assert!(rpc_json["result"]["content"].is_array());

        // `tools/call` without `text/event-stream` in `Accept` preserves the
        // existing `application/json` response path untouched.
        let json_call_resp = client
            .post(&mcp_url)
            .header(header::ACCEPT, "application/json")
            .header(MCP_SESSION_HEADER, &session_id)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "fs_list", "arguments": { "path": "." } }
            }))
            .send()
            .await
            .expect("POST /mcp tools/call JSON fallback");
        assert_eq!(json_call_resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(json_call_resp.headers(), header::CONTENT_TYPE.as_str()),
            Some("application/json")
        );
        let json_body: Value = json_call_resp.json().await.expect("JSON fallback body");
        assert_eq!(json_body["id"], json!(4));
        assert!(json_body["result"]["content"].is_array());
    }

    #[tokio::test]
    async fn gzip_compression_applies_to_json_and_html_and_skips_sse() {
        use std::io::Read;

        let mut ok_gzip = HeaderMap::new();
        ok_gzip.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip;q=0.8"),
        );
        assert!(accepts_gzip(&ok_gzip));

        let mut rejected_gzip = HeaderMap::new();
        rejected_gzip.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip;q=0, br"),
        );
        assert!(!accepts_gzip(&rejected_gzip));
        assert!(!accepts_gzip(&HeaderMap::new()));

        let state = AppState::new(NodePolicy::default(), None, true);
        state.bound_port.store(18096, Ordering::Relaxed);
        let addr = spawn_test_server(state).await;
        let client = reqwest::Client::new();

        // JSON `/health` compresses when client advertises `Accept-Encoding: gzip`.
        let health_gz = client
            .get(format!("http://{addr}/health"))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("gzipped GET /health");
        assert_eq!(health_gz.status(), StatusCode::OK);
        assert_eq!(
            header_str(health_gz.headers(), header::CONTENT_ENCODING.as_str()),
            Some("gzip")
        );
        assert!(
            header_str(health_gz.headers(), header::VARY.as_str())
                .is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")),
            "compressed response must advertise Vary: Accept-Encoding"
        );
        let gz_bytes = health_gz.bytes().await.expect("gzipped /health bytes");
        let mut decoder = flate2::read::GzDecoder::new(&gz_bytes[..]);
        let mut decoded_health = String::new();
        decoder
            .read_to_string(&mut decoded_health)
            .expect("decompress gzipped /health");
        let health_json: Value = serde_json::from_str(&decoded_health).expect("health JSON");
        assert_eq!(health_json["status"], json!("ok"));
        assert_eq!(health_json["bound_port"], json!(18096));

        // HTML dashboard `/` compresses when client advertises `Accept-Encoding: gzip`.
        let html_gz = client
            .get(format!("http://{addr}/"))
            .header(header::ACCEPT, "text/html")
            .header(header::USER_AGENT, "Mozilla/5.0")
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("gzipped GET / HTML");
        assert_eq!(html_gz.status(), StatusCode::OK);
        assert_eq!(
            header_str(html_gz.headers(), header::CONTENT_ENCODING.as_str()),
            Some("gzip")
        );
        let html_gz_bytes = html_gz.bytes().await.expect("gzipped HTML bytes");
        let mut html_decoder = flate2::read::GzDecoder::new(&html_gz_bytes[..]);
        let mut decoded_html = String::new();
        html_decoder
            .read_to_string(&mut decoded_html)
            .expect("decompress gzipped HTML");
        assert!(decoded_html.contains("<html"));

        // Plain `/health` without `Accept-Encoding` stays uncompressed.
        let health_plain = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .expect("plain GET /health");
        assert_eq!(health_plain.status(), StatusCode::OK);
        assert!(health_plain
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_none());

        // `GET /mcp` SSE stream stays uncompressed even with `Accept-Encoding: gzip`.
        let sse_resp = client
            .get(format!("http://{addr}/mcp"))
            .header(header::ACCEPT, "text/event-stream")
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("GET /mcp SSE");
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert!(
            header_str(sse_resp.headers(), header::CONTENT_TYPE.as_str())
                .is_some_and(|ct| ct.starts_with("text/event-stream"))
        );
        assert!(sse_resp.headers().get(header::CONTENT_ENCODING).is_none());
    }

    #[tokio::test]
    async fn start_node_propagates_drifted_port_to_handle_and_health_metadata() {
        let busy_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind occupied listener");
        let busy_port = busy_listener
            .local_addr()
            .expect("read occupied local_addr")
            .port();

        let config = NodeConfig {
            host: "127.0.0.1".to_string(),
            port: busy_port,
            no_auth: true,
            funnel: false,
            cloudflare: false,
            token: None,
            token_file: PathBuf::new(),
            ..NodeConfig::default()
        };
        let handle = start_node(config, None)
            .await
            .expect("start node on fallback port");
        let bound_port = handle.local_addr().port();
        assert_eq!(handle.requested_port(), busy_port);
        assert_ne!(bound_port, busy_port);
        assert!(handle.port_drifted());

        let client = reqwest::Client::new();
        let health_json: Value = client
            .get(format!("http://{}/health", handle.local_addr()))
            .send()
            .await
            .expect("GET /health on drifted port")
            .json()
            .await
            .expect("parse drifted /health JSON");
        assert_eq!(health_json["port"], json!(bound_port));
        assert_eq!(health_json["bound_port"], json!(bound_port));
        assert_eq!(health_json["requested_port"], json!(busy_port));
        assert_eq!(health_json["port_drifted"], json!(true));

        handle.shutdown().await.expect("shutdown drifted node");
        drop(busy_listener);
    }
}
