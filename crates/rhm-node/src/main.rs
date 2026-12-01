use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures_util::stream::{self, Stream};
use rhm_core::node_tools;
use rhm_core::policy::NodePolicy;
use rhm_core::protocol::{JsonRpcRequest, JsonRpcResponse};
use rhm_core::tools;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tower_http::cors::CorsLayer;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

const MCP_SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "2024-11-05";
const SESSION_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Parser)]
#[command(
    name = "rhm-node",
    version,
    about = "Remote Harness MCP standalone node"
)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8096)]
    port: u16,
    #[arg(long, env = "MESH_WORKSPACE")]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        env = "MESH_READ_ONLY",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    read_only: bool,
    /// Restrict mutating filesystem tools to these roots (repeatable).
    #[arg(long = "write-root", env = "MESH_WRITE_ROOTS", value_delimiter = ',')]
    write_roots: Vec<PathBuf>,
    #[arg(
        long,
        env = "MESH_NO_SHELL",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_shell: bool,
    #[arg(long, env = "MESH_TOKEN")]
    token: Option<String>,
    /// Explicitly allow unauthenticated requests (Cloudflare Tunnel / local).
    #[arg(
        long,
        env = "MESH_NO_AUTH",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_auth: bool,
    #[arg(long, env = "MESH_SERVER_NAME")]
    server_name: Option<String>,
}

struct SsePayload {
    event: Option<&'static str>,
    data: String,
}

struct SessionEntry {
    tx: mpsc::Sender<SsePayload>,
    rx: Option<mpsc::Receiver<SsePayload>>,
    streaming: bool,
}

/// Removes an SSE session from the registry when its response stream is dropped.
struct SessionGuard {
    id: String,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl SessionGuard {
    fn new(id: String, sessions: Arc<Mutex<HashMap<String, SessionEntry>>>) -> Self {
        Self { id, sessions }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        lock_sessions(&self.sessions).remove(&self.id);
    }
}

#[derive(Clone)]
struct AppState {
    /// Shared with every request so `node_control` changes survive the request.
    policy: Arc<Mutex<NodePolicy>>,
    token: Option<Arc<str>>,
    no_auth: bool,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl AppState {
    fn new(policy: NodePolicy, token: Option<String>, no_auth: bool) -> Self {
        let token = token
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
            .map(Arc::<str>::from);
        Self {
            policy: Arc::new(Mutex::new(policy)),
            token,
            no_auth,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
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

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(health_payload(&state))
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
    let active_sse_sessions = lock_sessions(&state.sessions)
        .values()
        .filter(|session| session.streaming)
        .count();

    json!({
        "status": "ok",
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "server": &server_name,
        "server_name": &server_name,
        "name": &server_name,
        "read_only": read_only,
        "workspace": workspace,
        "active_sse_sessions": active_sse_sessions,
    })
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

fn is_public_request(method: &Method, path: &str) -> bool {
    method == &Method::GET && matches!(path, "/" | "/health")
}

fn bearer_credential(value: &str) -> Option<&str> {
    let (scheme, credential) = value.trim().split_once(' ')?;
    let credential = credential.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !credential.is_empty()).then_some(credential)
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

    if query_param(query, "token")
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    {
        return true;
    }

    false
}

async fn auth_middleware(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.method() == &Method::OPTIONS
        || is_public_request(request.method(), request.uri().path())
        || request_is_authorized(
            state.token.as_deref(),
            state.no_auth,
            request.headers(),
            request.uri().query(),
        )
    {
        return next.run(request).await;
    }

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

/// Create a session (or reuse an existing one) for `initialize`.
fn ensure_session(state: &AppState, preferred: Option<String>) -> String {
    let mut sessions = lock_sessions(&state.sessions);
    if let Some(id) = preferred.as_deref().filter(|id| sessions.contains_key(*id)) {
        return id.to_string();
    }

    let mut id = preferred
        .filter(|id| !id.is_empty())
        .unwrap_or_else(new_session_id);
    while sessions.contains_key(&id) {
        id = new_session_id();
    }

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    sessions.insert(
        id.clone(),
        SessionEntry {
            tx,
            rx: Some(rx),
            streaming: false,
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
    let (id, tx, rx) = if let Some(id) = preferred.filter(|id| !id.is_empty()) {
        let (tx, rx) = {
            let mut sessions = lock_sessions(&state.sessions);
            let Some(entry) = sessions.get_mut(&id) else {
                return Err(StatusCode::NOT_FOUND);
            };
            let Some(rx) = entry.rx.take() else {
                return Err(StatusCode::CONFLICT);
            };
            entry.streaming = true;
            (entry.tx.clone(), rx)
        };
        (id, tx, rx)
    } else {
        let id = new_session_id();
        let (tx, rx) = {
            let mut sessions = lock_sessions(&state.sessions);
            let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
            sessions.insert(
                id.clone(),
                SessionEntry {
                    tx: tx.clone(),
                    rx: None,
                    streaming: true,
                },
            );
            (tx, rx)
        };
        (id, tx, rx)
    };

    let guard = SessionGuard::new(id.clone(), Arc::clone(&state.sessions));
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
    guard: SessionGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    stream::unfold((rx, guard), |(mut rx, guard)| async move {
        match rx.recv().await {
            Some(payload) => {
                let event = Ok::<Event, Infallible>(payload_to_event(payload));
                Some((event, (rx, guard)))
            }
            None => None,
        }
    })
}

fn sse_response(state: &AppState, endpoint_path: &str, preferred: Option<String>) -> Response {
    match attach_sse(state, preferred) {
        Ok((id, tx, rx, guard)) => {
            let endpoint = format!("{endpoint_path}?session_id={id}");
            let _ = tx.try_send(SsePayload {
                event: Some("endpoint"),
                data: endpoint,
            });
            let stream = sse_stream(rx, guard);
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
    sse_response(&state, "/messages", session_id_from(&headers, &params))
}

async fn sse_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    sse_response(&state, "/mcp", session_id_from(&headers, &params))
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

// ---------------------------------------------------------------------------
// JSON-RPC / MCP
// ---------------------------------------------------------------------------

struct RpcOutcome {
    response: Option<JsonRpcResponse>,
    session_id: Option<String>,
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
            let server_name = lock_policy(&state.policy).server_name.clone();
            session_id = Some(session);
            JsonRpcResponse::ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": server_name,
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
        }
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tools::list_tools() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = params
                .get("arguments")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = tools::call_tool_with_policy_lock(state.policy.as_ref(), name, &arguments);
            JsonRpcResponse::ok(id, mcp_call_tool_result_for(name, result))
        }
        other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}")),
    };

    RpcOutcome {
        response: Some(response),
        session_id,
    }
}

async fn mcp_rpc(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    Json(request): Json<JsonRpcRequest>,
) -> Response {
    let requested_session = session_id_from(&headers, &params);
    let outcome = dispatch_rpc(&state, request, requested_session.clone());

    let Some(response) = outcome.response else {
        return StatusCode::ACCEPTED.into_response();
    };

    if let Some(session_id) = requested_session.as_deref() {
        let body = serde_json::to_string(&response).unwrap_or_default();
        forward_to_session(&state, session_id, &body);
    }

    let mut http_response = Json(response).into_response();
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
fn mcp_call_tool_result_for(tool_name: &str, result: Result<Value, String>) -> Value {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_job_output = tool_name == "job_output" && value.get("status").is_some();
            let is_error = value.get("error").is_some() && !is_job_output;
            (value, is_error)
        }
        Err(message) => (json!({ "error": message }), true),
    };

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
// Router / main
// ---------------------------------------------------------------------------

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(health))
        .route("/health", get(health))
        .route("/sse", get(sse_messages))
        .route("/messages", post(mcp_rpc))
        .route("/mcp", get(sse_mcp).post(mcp_rpc).delete(delete_session))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let cli = Cli::parse();
    let mut policy = NodePolicy {
        read_only: cli.read_only,
        allow_shell: !cli.no_shell,
        ..NodePolicy::default()
    };
    if let Some(workspace) = cli.workspace {
        policy.workspace = workspace;
    }
    if !cli.write_roots.is_empty() {
        policy.write_roots = cli.write_roots;
    }
    if let Some(server_name) = cli.server_name {
        policy.server_name = server_name;
    }

    // Utility tools (`mesh_status`, `system_vitals`, ...) keep a process-wide
    // view too; `node_control` keeps it in sync with the shared request policy.
    node_tools::initialize_node_state(policy.clone());

    let state = AppState::new(policy, cli.token, cli.no_auth);
    let auth_mode = if state.no_auth {
        "no-auth"
    } else if state.token.is_some() {
        "bearer"
    } else {
        "open"
    };
    let app = build_router(state);

    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse()?;
    tracing::info!(%addr, auth = auth_mode, "rhm-node listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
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
        assert_eq!(result["capabilities"]["tools"], json!({}));
        assert_eq!(
            result["serverInfo"]["name"],
            json!(NodePolicy::default().server_name)
        );
        assert!(!outcome.session_id.unwrap().is_empty());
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
    fn node_control_mode_persists_across_requests() {
        let directory = TestDir::new();
        let state = test_state(directory.path());

        let read_only = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "mode", "mode": "read_only" }),
        );
        assert_eq!(read_only["isError"], false, "{read_only}");
        assert!(lock_policy(&state.policy).read_only);

        let full = call_tool_rpc(
            &state,
            "node_control",
            json!({ "action": "mode", "mode": "full" }),
        );
        assert_eq!(full["isError"], false, "{full}");
        assert!(!lock_policy(&state.policy).read_only);
    }

    #[test]
    fn token_auth_accepts_bearer_and_query_but_rejects_wrong_credentials() {
        let token = "s3cret-token";
        let empty = HeaderMap::new();
        assert!(!request_is_authorized(Some(token), false, &empty, None));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer s3cret-token"),
        );
        assert!(request_is_authorized(Some(token), false, &headers, None));

        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        assert!(!request_is_authorized(Some(token), false, &headers, None));

        assert!(request_is_authorized(
            Some(token),
            false,
            &empty,
            Some("foo=1&token=s3cret-token")
        ));
        assert!(!request_is_authorized(
            Some(token),
            false,
            &empty,
            Some("token=wrong")
        ));
    }

    #[test]
    fn no_auth_mode_allows_unauthenticated_requests() {
        assert!(request_is_authorized(
            Some("s3cret-token"),
            true,
            &HeaderMap::new(),
            None
        ));
        assert!(request_is_authorized(None, false, &HeaderMap::new(), None));
    }

    #[test]
    fn health_and_root_are_public_get_routes() {
        assert!(is_public_request(&Method::GET, "/"));
        assert!(is_public_request(&Method::GET, "/health"));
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
    fn cli_parses_no_auth_and_standalone_flags() {
        let workspace = std::env::temp_dir().to_string_lossy().into_owned();
        let cli = Cli::try_parse_from([
            "rhm-node",
            "--host",
            "0.0.0.0",
            "--port",
            "9001",
            "--workspace",
            workspace.as_str(),
            "--read-only",
            "--no-shell",
            "--token",
            "secret",
            "--no-auth",
            "--server-name",
            "node-a",
        ])
        .expect("parse standalone CLI flags");

        assert_eq!(cli.host, "0.0.0.0");
        assert_eq!(cli.port, 9001);
        assert_eq!(cli.workspace, Some(PathBuf::from(workspace.as_str())));
        assert!(cli.read_only);
        assert!(cli.no_shell);
        assert_eq!(cli.token.as_deref(), Some("secret"));
        assert!(cli.no_auth);
        assert_eq!(cli.server_name.as_deref(), Some("node-a"));
    }
}
