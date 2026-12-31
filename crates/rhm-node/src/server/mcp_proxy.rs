//! Local MCP server proxy endpoints mounted at `/mcp/{slug}` under the active tunnel
//! (Tailscale Funnel, Cloudflare Quick Tunnel, or Localhost).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::future::join_all;
use futures_util::stream;
use rhm_core::tools_hub::{self, LocalMcpServer, McpTransport};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as TokioMutex;

use super::AppState;

const STDIO_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const HTTP_PROXY_TIMEOUT: Duration = Duration::from_secs(120);
const DYNAMIC_TOOLS_CACHE_TTL: Duration = Duration::from_secs(60);
const DYNAMIC_TOOLS_LIST_TIMEOUT: Duration = Duration::from_secs(5);

static INTERNAL_RPC_ID: AtomicU64 = AtomicU64::new(1);

fn next_internal_rpc_id() -> u64 {
    INTERNAL_RPC_ID.fetch_add(1, Ordering::Relaxed)
}

fn sanitize_slug_for_tool_prefix(slug: &str) -> String {
    slug.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn namespaced_tool_name(slug: &str, tool_name: &str) -> String {
    let prefix = sanitize_slug_for_tool_prefix(slug);
    format!("mcp_{prefix}__{tool_name}")
}

pub(crate) fn parse_namespaced_tool_name(full: &str) -> Option<(String, String)> {
    let rest = full.strip_prefix("mcp_")?;
    let (slug_clean, tool_name) = rest.split_once("__")?;
    if slug_clean.is_empty() || tool_name.is_empty() {
        return None;
    }
    let cfg = tools_hub::load_config();
    let srv = tools_hub::effective_mcp_servers(&cfg)
        .into_iter()
        .find(|s| s.enabled && sanitize_slug_for_tool_prefix(&s.id) == slug_clean)?;
    Some((srv.id, tool_name.to_string()))
}

struct CachedTools {
    fetched_at: Instant,
    tools: Vec<Value>,
}

struct StdioMcpProcess {
    /// Fingerprint of command+args+cwd+env so config edits automatically respawn.
    fingerprint: String,
    initialized: bool,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn augmented_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_os) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_os));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    if let Some(ref h) = home {
        dirs.push(h.join(".local").join("bin"));
        dirs.push(h.join(".cargo").join("bin"));
        dirs.push(h.join(".bun").join("bin"));
        dirs.push(h.join("go").join("bin"));
        dirs.push(h.join("bin"));
        dirs.push(h.join(".dotnet").join("tools"));
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(appdata.join("npm"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
            dirs.push(local.join("Programs").join("Python").join("Launcher"));
            dirs.push(local.join("Programs").join("nodejs"));
            dirs.push(local.join("RemoteHarnessMCP"));
        }
        dirs.push(PathBuf::from(r"C:\Program Files\nodejs"));
    }
    #[cfg(not(windows))]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
    }
    // Deduplicate while preserving order.
    let mut seen = BTreeSet::new();
    dirs.retain(|d| {
        if d.as_os_str().is_empty() {
            return false;
        }
        let key = d.to_string_lossy().to_ascii_lowercase();
        seen.insert(key)
    });
    dirs
}

fn resolve_stdio_command(program: &str, search_dirs: &[PathBuf]) -> PathBuf {
    let p = Path::new(program);
    if p.components().count() > 1 || p.is_absolute() {
        return p.to_path_buf();
    }
    #[cfg(windows)]
    let exts: &[&str] = &["", ".exe", ".cmd", ".bat", ".com"];
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in search_dirs {
        for ext in exts {
            let candidate = if ext.is_empty() {
                dir.join(program)
            } else {
                dir.join(format!("{program}{ext}"))
            };
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(program)
}

fn join_search_path(search_dirs: &[PathBuf]) -> Option<OsString> {
    std::env::join_paths(search_dirs).ok()
}

struct StdioMcpHandle {
    inner: TokioMutex<StdioMcpProcess>,
}

pub(crate) struct McpProxyManager {
    children: StdMutex<HashMap<String, Arc<StdioMcpHandle>>>,
    errors: StdMutex<BTreeMap<String, String>>,
    tools_cache: StdMutex<HashMap<String, CachedTools>>,
    http: reqwest::Client,
}

impl McpProxyManager {
    pub(super) fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(HTTP_PROXY_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            children: StdMutex::new(HashMap::new()),
            errors: StdMutex::new(BTreeMap::new()),
            tools_cache: StdMutex::new(HashMap::new()),
            http,
        }
    }

    pub(super) fn invalidate_tools_cache(&self, slug: &str) {
        self.tools_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(slug);
    }

    pub(super) fn running_slugs(&self) -> BTreeSet<String> {
        self.children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub(super) fn errors_snapshot(&self) -> BTreeMap<String, String> {
        self.errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_error(&self, slug: &str, err: String) {
        self.errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(slug.to_string(), err);
    }

    fn clear_error(&self, slug: &str) {
        self.errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(slug);
    }

    pub(super) async fn stop_server(&self, slug: &str) {
        self.clear_error(slug);
        self.invalidate_tools_cache(slug);
        let removed = self
            .children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(slug);
        if let Some(handle) = removed {
            let mut proc = handle.inner.lock().await;
            let _ = proc.child.kill().await;
        }
    }

    pub(super) async fn stop_all(&self) {
        self.tools_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let handles: Vec<Arc<StdioMcpHandle>> = {
            let mut map = self.children.lock().unwrap_or_else(|p| p.into_inner());
            map.drain().map(|(_, v)| v).collect()
        };
        for handle in handles {
            let mut proc = handle.inner.lock().await;
            let _ = proc.child.kill().await;
        }
    }

    fn server_fingerprint(srv: &LocalMcpServer) -> String {
        serde_json::to_string(&(&srv.command, &srv.args, &srv.cwd, &srv.env)).unwrap_or_default()
    }

    fn spawn_stdio(srv: &LocalMcpServer) -> Result<StdioMcpProcess, String> {
        let search_dirs = augmented_search_dirs();
        let resolved = resolve_stdio_command(&srv.command, &search_dirs);

        #[cfg(windows)]
        let mut cmd = {
            let ext = resolved
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(ext.as_str(), "cmd" | "bat") {
                let mut c = Command::new("cmd.exe");
                c.arg("/C").arg(&resolved).args(&srv.args);
                c
            } else {
                let mut c = Command::new(&resolved);
                c.args(&srv.args);
                c
            }
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut c = Command::new(&resolved);
            c.args(&srv.args);
            c
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(ref cwd) = srv.cwd {
            cmd.current_dir(cwd);
        }
        if !srv.env.keys().any(|k| k.eq_ignore_ascii_case("PATH")) {
            if let Some(joined) = join_search_path(&search_dirs) {
                cmd.env("PATH", joined);
            }
        }
        for (k, v) in &srv.env {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn '{}' (resolved '{}'): {e}",
                srv.command,
                resolved.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open stdin pipe".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to open stdout pipe".to_string())?;
        Ok(StdioMcpProcess {
            fingerprint: Self::server_fingerprint(srv),
            initialized: false,
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    async fn get_or_spawn(
        &self,
        srv: &LocalMcpServer,
        is_initialize: bool,
    ) -> Result<Arc<StdioMcpHandle>, String> {
        let fp = Self::server_fingerprint(srv);
        let existing = self
            .children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&srv.id)
            .cloned();

        if let Some(handle) = existing {
            let mut proc = handle.inner.lock().await;
            let alive = proc.child.try_wait().ok().flatten().is_none();
            let needs_respawn = is_initialize && proc.initialized;
            if alive && proc.fingerprint == fp && !needs_respawn {
                drop(proc);
                return Ok(handle);
            }
            let _ = proc.child.kill().await;
        }

        let spawned = Self::spawn_stdio(srv)?;
        let handle = Arc::new(StdioMcpHandle {
            inner: TokioMutex::new(spawned),
        });
        self.children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(srv.id.clone(), Arc::clone(&handle));
        Ok(handle)
    }

    async fn forward_stdio(
        &self,
        srv: &LocalMcpServer,
        payload: &Value,
    ) -> Result<Option<Value>, String> {
        let is_initialize = payload.get("method").and_then(|v| v.as_str()) == Some("initialize");
        let handle = self
            .get_or_spawn(srv, is_initialize)
            .await
            .inspect_err(|e| {
                self.set_error(&srv.id, e.clone());
            })?;

        let req_id = payload.get("id").cloned();
        let mut line = serde_json::to_string(payload)
            .map_err(|e| format!("failed to serialize JSON-RPC request: {e}"))?;
        line.push('\n');

        let mut proc = handle.inner.lock().await;
        if let Err(e) = proc.stdin.write_all(line.as_bytes()).await {
            let _ = proc.child.kill().await;
            drop(proc);
            self.children
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&srv.id);
            let msg = format!("stdin write failed: {e}");
            self.set_error(&srv.id, msg.clone());
            return Err(msg);
        }
        let _ = proc.stdin.flush().await;

        // JSON-RPC notifications (no `id`) expect no response.
        if req_id.is_none() {
            self.clear_error(&srv.id);
            return Ok(None);
        }

        let expected_id = req_id.unwrap();
        let read_fut = async {
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = proc
                    .stdout
                    .read_line(&mut buf)
                    .await
                    .map_err(|e| format!("stdout read failed: {e}"))?;
                if n == 0 {
                    return Err("MCP child process closed stdout (exited)".to_string());
                }
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if val.get("id") == Some(&expected_id)
                    || (val.get("result").is_some() || val.get("error").is_some())
                {
                    return Ok(Some(val));
                }
            }
        };

        match tokio::time::timeout(STDIO_CALL_TIMEOUT, read_fut).await {
            Ok(Ok(res)) => {
                if is_initialize {
                    proc.initialized = true;
                }
                self.clear_error(&srv.id);
                Ok(res)
            }
            Ok(Err(e)) => {
                let _ = proc.child.kill().await;
                drop(proc);
                self.children
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&srv.id);
                self.set_error(&srv.id, e.clone());
                Err(e)
            }
            Err(_) => {
                let msg = format!(
                    "MCP server '{}' timed out after {}s",
                    srv.id,
                    STDIO_CALL_TIMEOUT.as_secs()
                );
                self.set_error(&srv.id, msg.clone());
                Err(msg)
            }
        }
    }

    async fn forward_http(
        &self,
        srv: &LocalMcpServer,
        headers: &HeaderMap,
        body: Bytes,
    ) -> (Response, Result<Value, String>) {
        let Some(ref url) = srv.url else {
            let msg = "HTTP MCP server has no URL configured".to_string();
            return (
                jsonrpc_error(StatusCode::BAD_GATEWAY, -32000, &msg),
                Err(msg),
            );
        };
        let mut req = self
            .http
            .post(url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(body);
        if let Some(sid) = headers.get("mcp-session-id") {
            req = req.header("mcp-session-id", sid);
        }
        for (k, v) in &srv.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.send().await {
            Ok(resp) => {
                self.clear_error(&srv.id);
                let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
                let content_type = resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .cloned()
                    .unwrap_or_else(|| HeaderValue::from_static("application/json"));
                let ct_str = content_type.to_str().unwrap_or("").to_ascii_lowercase();
                let session_id = resp.headers().get("mcp-session-id").cloned();
                let bytes = resp.bytes().await.unwrap_or_default();
                let log_result = parse_http_proxy_log_result(status, &ct_str, &bytes);
                let mut builder = Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, content_type);
                if let Some(sid) = session_id {
                    builder = builder.header("mcp-session-id", sid);
                }
                let response = builder
                    .body(axum::body::Body::from(bytes))
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                (response, log_result)
            }
            Err(e) => {
                let msg = format!("upstream HTTP MCP error ({url}): {e}");
                self.set_error(&srv.id, msg.clone());
                (
                    jsonrpc_error(StatusCode::BAD_GATEWAY, -32000, &msg),
                    Err(msg),
                )
            }
        }
    }

    async fn ensure_stdio_initialized(&self, srv: &LocalMcpServer) -> Result<(), String> {
        let fp = Self::server_fingerprint(srv);
        let existing = self
            .children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&srv.id)
            .cloned();
        if let Some(handle) = existing {
            let mut proc = handle.inner.lock().await;
            let alive = proc.child.try_wait().ok().flatten().is_none();
            if alive && proc.fingerprint == fp && proc.initialized {
                return Ok(());
            }
        }

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": next_internal_rpc_id(),
            "method": "initialize",
            "params": {
                "protocolVersion": super::PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "remote-harness-mcp-proxy",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        });
        let init_resp = tokio::time::timeout(
            DYNAMIC_TOOLS_LIST_TIMEOUT,
            self.forward_stdio(srv, &init_req),
        )
        .await
        .map_err(|_| format!("MCP server '{}' initialize timed out", srv.id))??;
        if let Some(err) = init_resp.as_ref().and_then(|v| v.get("error")) {
            return Err(format!("MCP server '{}' initialize error: {err}", srv.id));
        }

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        let _ = self.forward_stdio(srv, &notif).await;
        Ok(())
    }

    async fn call_http_jsonrpc(
        &self,
        srv: &LocalMcpServer,
        payload: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let Some(ref url) = srv.url else {
            return Err(format!(
                "HTTP MCP server '{}' has no URL configured",
                srv.id
            ));
        };
        let mut req = self
            .http
            .post(url)
            .timeout(timeout)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(payload);
        for (k, v) in &srv.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send().await.map_err(|e| {
            let msg = format!("upstream HTTP MCP error ({url}): {e}");
            self.set_error(&srv.id, msg.clone());
            msg
        })?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("failed reading HTTP MCP response: {e}"))?;
        if !status.is_success() {
            let msg = format!(
                "upstream HTTP MCP returned {status}: {}",
                text.chars().take(300).collect::<String>()
            );
            self.set_error(&srv.id, msg.clone());
            return Err(msg);
        }
        self.clear_error(&srv.id);
        if content_type.contains("text/event-stream") {
            let mut last_rpc: Option<Value> = None;
            for line in text.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let trimmed = data.trim();
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                        if val.get("result").is_some() || val.get("error").is_some() {
                            last_rpc = Some(val);
                        }
                    }
                }
            }
            last_rpc.ok_or_else(|| "upstream SSE stream contained no JSON-RPC response".to_string())
        } else {
            serde_json::from_str::<Value>(&text)
                .map_err(|e| format!("invalid JSON from upstream HTTP MCP: {e}"))
        }
    }

    async fn send_internal_rpc(
        &self,
        srv: &LocalMcpServer,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": next_internal_rpc_id(),
            "method": method,
            "params": params,
        });
        let raw = match srv.transport {
            McpTransport::Stdio => {
                self.ensure_stdio_initialized(srv).await?;
                tokio::time::timeout(timeout, self.forward_stdio(srv, &payload))
                    .await
                    .map_err(|_| {
                        format!(
                            "MCP server '{}' method '{}' timed out after {}s",
                            srv.id,
                            method,
                            timeout.as_secs()
                        )
                    })??
                    .ok_or_else(|| {
                        format!(
                            "MCP server '{}' returned no response for '{method}'",
                            srv.id
                        )
                    })?
            }
            McpTransport::Http => self.call_http_jsonrpc(srv, &payload, timeout).await?,
        };
        if let Some(err) = raw.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            return Err(format!("MCP server '{}' error: {msg}", srv.id));
        }
        Ok(raw.get("result").cloned().unwrap_or_else(|| json!({})))
    }

    pub(crate) async fn list_server_tools(
        &self,
        srv: &LocalMcpServer,
        force_refresh: bool,
    ) -> Result<Vec<Value>, String> {
        if !force_refresh {
            let guard = self.tools_cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.get(&srv.id) {
                if cached.fetched_at.elapsed() < DYNAMIC_TOOLS_CACHE_TTL {
                    return Ok(cached.tools.clone());
                }
            }
        }
        let result = self
            .send_internal_rpc(srv, "tools/list", json!({}), DYNAMIC_TOOLS_LIST_TIMEOUT)
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.tools_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                srv.id.clone(),
                CachedTools {
                    fetched_at: Instant::now(),
                    tools: tools.clone(),
                },
            );
        Ok(tools)
    }

    pub(crate) async fn call_server_tool(
        &self,
        srv: &LocalMcpServer,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        self.send_internal_rpc(
            srv,
            "tools/call",
            json!({
                "name": tool_name,
                "arguments": arguments,
            }),
            STDIO_CALL_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn dynamic_tool_entries(&self) -> Vec<Value> {
        let cfg = tools_hub::load_config();
        let enabled: Vec<LocalMcpServer> = tools_hub::effective_mcp_servers(&cfg)
            .into_iter()
            .filter(|s| s.enabled && s.expose_mode == tools_hub::McpExposeMode::Inline)
            .collect();
        if enabled.is_empty() {
            return Vec::new();
        }
        let futs = enabled.into_iter().map(|srv| async move {
            match self.list_server_tools(&srv, false).await {
                Ok(tools) => tools
                    .into_iter()
                    .filter_map(|mut tool| {
                        let obj = tool.as_object_mut()?;
                        let orig_name = obj.get("name")?.as_str()?.to_string();
                        obj.insert(
                            "name".to_string(),
                            Value::String(namespaced_tool_name(&srv.id, &orig_name)),
                        );
                        let orig_desc = obj
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let prefixed_desc = if orig_desc.is_empty() {
                            format!("[MCP: {}] {}", srv.name, orig_name)
                        } else {
                            format!("[MCP: {}] {}", srv.name, orig_desc)
                        };
                        obj.insert("description".to_string(), Value::String(prefixed_desc));
                        if !obj.contains_key("inputSchema") {
                            obj.insert(
                                "inputSchema".to_string(),
                                json!({ "type": "object", "properties": {} }),
                            );
                        }
                        Some(tool)
                    })
                    .collect::<Vec<Value>>(),
                Err(err) => {
                    tracing::debug!(
                        server = %srv.id,
                        error = %err,
                        "skipping unavailable local MCP server during tools/list"
                    );
                    Vec::new()
                }
            }
        });
        join_all(futs).await.into_iter().flatten().collect()
    }
}

fn jsonrpc_error(status: StatusCode, code: i64, message: &str) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

fn find_server(slug: &str) -> Result<LocalMcpServer, Box<Response>> {
    let cfg = tools_hub::load_config();
    let Some(srv) = tools_hub::effective_mcp_servers(&cfg)
        .into_iter()
        .find(|s| s.id == slug)
    else {
        return Err(Box::new(jsonrpc_error(
            StatusCode::NOT_FOUND,
            -32004,
            &format!("Local MCP server '{slug}' not found"),
        )));
    };
    if !srv.enabled {
        return Err(Box::new(jsonrpc_error(
            StatusCode::SERVICE_UNAVAILABLE,
            -32003,
            &format!("Local MCP server '{slug}' is disabled"),
        )));
    }
    Ok(srv)
}

/// Extract the loggable `(tool_name, arguments)` for a standalone `/mcp/<slug>`
/// JSON-RPC request when it invokes a tool, resource, or prompt.
fn extract_proxy_log_target(slug: &str, payload: &Value) -> Option<(String, Value)> {
    let method = payload.get("method").and_then(Value::as_str)?;
    let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "tools/call" => {
            let remote_tool = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some((format!("mcp_{slug}__{remote_tool}"), args))
        }
        "resources/read" | "prompts/get" => Some((format!("mcp_{slug}__{method}"), params)),
        _ => None,
    }
}

fn jsonrpc_value_to_log_result(resp_val: &Value) -> Result<Value, String> {
    if let Some(err) = resp_val.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(msg);
    }
    if let Some(result) = resp_val.get("result") {
        return Ok(result.clone());
    }
    Ok(resp_val.clone())
}

fn parse_http_proxy_log_result(
    status: StatusCode,
    content_type: &str,
    bytes: &Bytes,
) -> Result<Value, String> {
    if !status.is_success() {
        let snippet = String::from_utf8_lossy(bytes);
        let trimmed = snippet.trim();
        let detail = if trimmed.is_empty() {
            format!("HTTP {}", status.as_u16())
        } else {
            format!(
                "HTTP {}: {}",
                status.as_u16(),
                trimmed.chars().take(160).collect::<String>()
            )
        };
        return Err(detail);
    }
    if content_type.contains("text/event-stream") {
        let text = String::from_utf8_lossy(bytes);
        let mut last_json: Option<Value> = None;
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                    last_json = Some(v);
                }
            }
        }
        if let Some(v) = last_json {
            return jsonrpc_value_to_log_result(&v);
        }
        return Ok(json!({ "status": status.as_u16() }));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => jsonrpc_value_to_log_result(&v),
        Err(_) => Ok(json!({ "status": status.as_u16() })),
    }
}

pub(super) async fn proxy_mcp_post(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let srv = match find_server(&slug) {
        Ok(s) => s,
        Err(resp) => return *resp,
    };

    let parsed_payload: Option<Value> = serde_json::from_slice(&body).ok();
    let log_ctx = parsed_payload
        .as_ref()
        .and_then(|p| extract_proxy_log_target(&slug, p))
        .map(|(tool_name, args)| {
            let (call_id, args_summary, args_full, started) =
                super::mcp::begin_external_tool_call(&state, &tool_name, &args);
            (tool_name, call_id, args_summary, args_full, started)
        });
    let log_source = format!("proxy:/mcp/{slug}");

    match srv.transport {
        McpTransport::Http => {
            let (resp, log_res) = state.mcp_proxy.forward_http(&srv, &headers, body).await;
            if let Some((tool_name, call_id, args_summary, args_full, started)) = log_ctx {
                super::mcp::record_external_tool_call(
                    &state,
                    call_id,
                    &tool_name,
                    args_summary,
                    args_full,
                    started,
                    log_res,
                    &log_source,
                );
            }
            resp
        }
        McpTransport::Stdio => {
            let payload: Value = match parsed_payload {
                Some(v) => v,
                None => match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        return jsonrpc_error(
                            StatusCode::BAD_REQUEST,
                            -32700,
                            &format!("Invalid JSON-RPC payload: {e}"),
                        );
                    }
                },
            };
            let sid = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .unwrap_or_else(|| format!("rhm-proxy-{slug}"));
            match state.mcp_proxy.forward_stdio(&srv, &payload).await {
                Ok(Some(resp_val)) => {
                    if let Some((tool_name, call_id, args_summary, args_full, started)) = log_ctx {
                        let log_res = jsonrpc_value_to_log_result(&resp_val);
                        super::mcp::record_external_tool_call(
                            &state,
                            call_id,
                            &tool_name,
                            args_summary,
                            args_full,
                            started,
                            log_res,
                            &log_source,
                        );
                    }
                    let mut resp = (StatusCode::OK, Json(resp_val)).into_response();
                    if let Ok(hv) = HeaderValue::from_str(&sid) {
                        resp.headers_mut().insert("mcp-session-id", hv);
                    }
                    resp
                }
                Ok(None) => {
                    if let Some((tool_name, call_id, args_summary, args_full, started)) = log_ctx {
                        super::mcp::record_external_tool_call(
                            &state,
                            call_id,
                            &tool_name,
                            args_summary,
                            args_full,
                            started,
                            Ok(json!({ "accepted": true })),
                            &log_source,
                        );
                    }
                    let mut resp = StatusCode::ACCEPTED.into_response();
                    if let Ok(hv) = HeaderValue::from_str(&sid) {
                        resp.headers_mut().insert("mcp-session-id", hv);
                    }
                    resp
                }
                Err(e) => {
                    if let Some((tool_name, call_id, args_summary, args_full, started)) = log_ctx {
                        super::mcp::record_external_tool_call(
                            &state,
                            call_id,
                            &tool_name,
                            args_summary,
                            args_full,
                            started,
                            Err(e.clone()),
                            &log_source,
                        );
                    }
                    jsonrpc_error(StatusCode::BAD_GATEWAY, -32000, &e)
                }
            }
        }
    }
}

pub(super) async fn proxy_mcp_get(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let srv = match find_server(&slug) {
        Ok(s) => s,
        Err(resp) => return *resp,
    };

    match srv.transport {
        McpTransport::Http => {
            if let Some(ref url) = srv.url {
                let mut req = state
                    .mcp_proxy
                    .http
                    .get(url)
                    .header(header::ACCEPT, "text/event-stream");
                if let Some(sid) = headers.get("mcp-session-id") {
                    req = req.header("mcp-session-id", sid);
                }
                for (k, v) in &srv.headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                match req.send().await {
                    Ok(resp) => {
                        let status =
                            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
                        let ct = resp
                            .headers()
                            .get(header::CONTENT_TYPE)
                            .cloned()
                            .unwrap_or_else(|| HeaderValue::from_static("text/event-stream"));
                        let body = resp.bytes().await.unwrap_or_default();
                        return Response::builder()
                            .status(status)
                            .header(header::CONTENT_TYPE, ct)
                            .body(axum::body::Body::from(body))
                            .unwrap_or_else(|_| StatusCode::OK.into_response());
                    }
                    Err(e) => {
                        return jsonrpc_error(
                            StatusCode::BAD_GATEWAY,
                            -32000,
                            &format!("upstream GET failed: {e}"),
                        );
                    }
                }
            }
            StatusCode::METHOD_NOT_ALLOWED.into_response()
        }
        McpTransport::Stdio => {
            let sid = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .unwrap_or_else(|| format!("rhm-proxy-{slug}"));
            let s = stream::pending::<Result<Event, Infallible>>();
            let sse = Sse::new(s).keep_alive(
                KeepAlive::new()
                    .interval(Duration::from_secs(20))
                    .text("keep-alive"),
            );
            let mut resp = sse.into_response();
            if let Ok(hv) = HeaderValue::from_str(&sid) {
                resp.headers_mut().insert("mcp-session-id", hv);
            }
            resp
        }
    }
}

pub(super) async fn proxy_mcp_delete(
    State(_state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
) -> Response {
    match find_server(&slug) {
        Ok(_) => StatusCode::OK.into_response(),
        Err(resp) => *resp,
    }
}

#[cfg(test)]
mod proxy_logging_tests {
    use super::*;
    use crate::server::{lock_recent_logs, AppState, NodeEvent};
    use rhm_core::policy::NodePolicy;
    use std::sync::{Arc, Mutex};

    #[test]
    fn extract_proxy_log_target_handles_tools_call_and_ignores_list() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "send_message",
                "arguments": { "chat_id": 123, "text": "hello" }
            }
        });
        let (tool, args) = extract_proxy_log_target("tg-local", &call).expect("tracked");
        assert_eq!(tool, "mcp_tg-local__send_message");
        assert_eq!(args["chat_id"], json!(123));

        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} });
        assert!(extract_proxy_log_target("tg-local", &list).is_none());
    }

    #[test]
    fn parse_http_proxy_log_result_handles_json_sse_and_errors() {
        let ok_json = Bytes::from_static(
            br#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"sent!"}]}}"#,
        );
        let parsed = parse_http_proxy_log_result(StatusCode::OK, "application/json", &ok_json)
            .expect("ok json");
        assert_eq!(parsed["content"][0]["text"], json!("sent!"));

        let sse = Bytes::from_static(
            b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n",
        );
        let parsed_sse =
            parse_http_proxy_log_result(StatusCode::OK, "text/event-stream", &sse).expect("ok sse");
        assert_eq!(parsed_sse["ok"], json!(true));

        let rpc_err = Bytes::from_static(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"rate limited"}}"#,
        );
        let err =
            parse_http_proxy_log_result(StatusCode::OK, "application/json", &rpc_err).unwrap_err();
        assert!(err.contains("rate limited"));
    }

    #[test]
    fn external_proxy_tool_call_records_recent_logs_and_events() {
        let events: Arc<Mutex<Vec<NodeEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let mut state = AppState::new(
            NodePolicy {
                workspace: std::env::temp_dir(),
                ..NodePolicy::default()
            },
            None,
            true,
        );
        state.on_event = Some(Arc::new(move |ev| {
            events_cb.lock().unwrap().push(ev);
        }));

        let args = json!({ "chat": "saved", "text": "ping" });
        let (call_id, args_summary, args_full, started) =
            super::super::mcp::begin_external_tool_call(
                &state,
                "mcp_tg-local__send_message",
                &args,
            );
        super::super::mcp::record_external_tool_call(
            &state,
            call_id,
            "mcp_tg-local__send_message",
            args_summary,
            args_full,
            started,
            Ok(json!({
                "content": [{ "type": "text", "text": "Message delivered" }],
                "isError": false
            })),
            "proxy:/mcp/tg-local",
        );

        let logs = lock_recent_logs(&state.recent_logs);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["tool"], json!("mcp_tg-local__send_message"));
        assert_eq!(logs[0]["source"], json!("proxy:/mcp/tg-local"));
        assert_eq!(logs[0]["ok"], json!(true));
        assert!(logs[0]["result_summary"]
            .as_str()
            .unwrap_or("")
            .contains("Message delivered"));

        let captured = events.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(matches!(captured[0], NodeEvent::ToolCallStarted { .. }));
        assert!(matches!(captured[1], NodeEvent::ToolCall { ok: true, .. }));
    }
}
