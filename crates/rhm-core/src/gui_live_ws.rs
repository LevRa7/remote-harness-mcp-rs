//! Lightweight, zero-extra-dependency RFC 6455 WebSocket client (`ws://`)
//! and Gemini Live `BidiGenerateContent` persistent session driver for `gui_agent`.
//!
//! Designed specifically for local/LAN Gemini Live proxies (e.g. `aistudio2api` on
//! `http://127.0.0.1:2048`) where Live models (`gemini-3.8-live`, `gemini-live-1`,
//! `gemini-3.1-flash-live-preview`, etc.) only support `bidiGenerateContent` over
//! WebSocket rather than `/v1/chat/completions`.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{json, Value};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BIDI_WS_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const OPENAI_REALTIME_WS_PATH: &str = "/v1/realtime";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveProtocol {
    GeminiBidi,
    OpenAiRealtime,
}

impl LiveProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GeminiBidi => "gemini_bidi",
            Self::OpenAiRealtime => "openai_realtime",
        }
    }
}

/// Returns `true` when the configured model ID is a Gemini Live / Bidi streaming model
/// that must be invoked via `BidiGenerateContent` WebSocket instead of HTTP chat completions.
pub fn is_gemini_live_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("-live")
        || lower.contains("live-")
        || lower.ends_with("live")
        || lower.contains("robotics-er-2-streaming")
}

/// Returns `true` when the configured model ID is an OpenAI / GPT Realtime streaming model
/// (e.g. `gpt-4o-realtime-preview`, `gpt-realtime`, `gpt-realtime-mini`).
pub fn is_openai_realtime_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("-realtime") || lower.contains("realtime-") || lower.ends_with("realtime")
}

/// Returns `true` for any realtime bidirectional streaming model (Gemini Live or GPT Realtime).
pub fn is_live_stream_model(model: &str) -> bool {
    is_gemini_live_model(model) || is_openai_realtime_model(model)
}

/// Detect which realtime WebSocket protocol should be used for a given model/endpoint.
pub fn detect_live_protocol(model: &str, base_url: &str) -> LiveProtocol {
    if is_openai_realtime_model(model) || base_url.to_ascii_lowercase().contains("/realtime") {
        LiveProtocol::OpenAiRealtime
    } else {
        LiveProtocol::GeminiBidi
    }
}

/// Derive the `ws://` or `wss://` OpenAI Realtime URL from a base URL and model name.
pub fn build_openai_realtime_ws_url(base_url: &str, model: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Realtime base_url is empty".to_string());
    }
    let m = model.trim();
    if let Some((scheme, rest)) = trimmed
        .strip_prefix("wss://")
        .map(|r| ("wss", r))
        .or_else(|| trimmed.strip_prefix("ws://").map(|r| ("ws", r)))
    {
        if rest.contains("/realtime") {
            if m.is_empty() || trimmed.contains("model=") {
                return Ok(trimmed.to_string());
            }
            let sep = if trimmed.contains('?') { '&' } else { '?' };
            return Ok(format!("{trimmed}{sep}model={m}"));
        }
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid {scheme}:// base_url: {base_url}"));
        }
        return Ok(format!(
            "{scheme}://{authority}{OPENAI_REALTIME_WS_PATH}?model={m}"
        ));
    }
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("wss", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("ws", r)
    } else {
        ("ws", trimmed)
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("invalid base_url: {base_url}"));
    }
    Ok(format!(
        "{scheme}://{authority}{OPENAI_REALTIME_WS_PATH}?model={m}"
    ))
}

/// Derive the `ws://` or `wss://` `BidiGenerateContent` URL from an OpenAI-style `base_url`
/// (e.g. `http://127.0.0.1:2048/v1` -> `ws://127.0.0.1:2048/ws/...BidiGenerateContent?key=...`
/// or `https://generativelanguage.googleapis.com` -> `wss://generativelanguage.googleapis.com/ws/...`).
pub fn build_live_ws_url(base_url: &str, api_key: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Gemini Live base_url is empty".to_string());
    }

    if let Some((scheme, rest)) = trimmed
        .strip_prefix("wss://")
        .map(|r| ("wss", r))
        .or_else(|| trimmed.strip_prefix("ws://").map(|r| ("ws", r)))
    {
        if rest.contains("BidiGenerateContent") || rest.contains("/v1/live") {
            if api_key.trim().is_empty() || trimmed.contains("key=") {
                return Ok(trimmed.to_string());
            }
            let sep = if trimmed.contains('?') { '&' } else { '?' };
            return Ok(format!("{trimmed}{sep}key={}", api_key.trim()));
        }
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid {scheme}:// base_url: {base_url}"));
        }
        return Ok(format_ws_url(scheme, authority, api_key));
    }

    if let Some(rest) = trimmed.strip_prefix("https://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid https:// base_url: {base_url}"));
        }
        return Ok(format_ws_url("wss", authority, api_key));
    }

    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid http:// base_url: {base_url}"));
        }
        return Ok(format_ws_url("ws", authority, api_key));
    }

    // Bare host:port fallback
    let authority = trimmed.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("invalid base_url: {base_url}"));
    }
    Ok(format_ws_url("ws", authority, api_key))
}

fn format_ws_url(scheme: &str, authority: &str, api_key: &str) -> String {
    let key = api_key.trim();
    if key.is_empty() {
        format!("{scheme}://{authority}{BIDI_WS_PATH}")
    } else {
        format!("{scheme}://{authority}{BIDI_WS_PATH}?key={key}")
    }
}

/// Reply returned by a Gemini Live session for a single perception/action turn.
#[derive(Debug, Clone)]
pub struct LiveActionReply {
    pub call_id: Option<String>,
    pub args: Value,
    pub latency_ms: u64,
    pub raw_transcript: Option<String>,
}

#[derive(Clone)]
enum WsWriter {
    Plain(Arc<Mutex<TcpStream>>),
    Tls(Arc<Mutex<StreamOwned<ClientConnection, TcpStream>>>),
}

impl WsWriter {
    fn write_all_flushed(&self, bytes: &[u8]) -> Result<(), String> {
        match self {
            Self::Plain(m) => {
                let mut stream = m
                    .lock()
                    .map_err(|_| "WS writer mutex poisoned".to_string())?;
                stream
                    .write_all(bytes)
                    .map_err(|e| format!("WS write failed: {e}"))?;
                stream
                    .flush()
                    .map_err(|e| format!("WS flush failed: {e}"))?;
                Ok(())
            }
            Self::Tls(m) => {
                let mut stream = m
                    .lock()
                    .map_err(|_| "WS TLS writer mutex poisoned".to_string())?;
                stream
                    .write_all(bytes)
                    .map_err(|e| format!("WS TLS write failed: {e}"))?;
                stream
                    .flush()
                    .map_err(|e| format!("WS TLS flush failed: {e}"))?;
                Ok(())
            }
        }
    }
}

enum WsReader {
    Plain(TcpStream),
    Tls(Arc<Mutex<StreamOwned<ClientConnection, TcpStream>>>),
}

impl WsReader {
    fn set_plain_read_timeout(&self, timeout: Duration) {
        if let Self::Plain(stream) = self {
            let _ = stream.set_read_timeout(Some(timeout));
        }
    }

    fn read_exact_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> Result<(), String> {
        match self {
            Self::Plain(stream) => stream
                .read_exact(buf)
                .map_err(|e| format!("WS read failed: {e}")),
            Self::Tls(shared) => {
                let deadline = Instant::now() + timeout;
                let mut offset = 0;
                while offset < buf.len() {
                    let res = {
                        let mut tls = shared
                            .lock()
                            .map_err(|_| "WS TLS reader mutex poisoned".to_string())?;
                        tls.read(&mut buf[offset..])
                    };
                    match res {
                        Ok(0) => return Err("WS TLS stream closed (EOF)".to_string()),
                        Ok(n) => offset += n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            if Instant::now() >= deadline {
                                return Err(format!("WS TLS read timed out: {e}"));
                            }
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => return Err(format!("WS TLS read failed: {e}")),
                    }
                }
                Ok(())
            }
        }
    }
}

fn tls_client_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("rustls protocol config failed: {e}"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        })
        .clone()
}

/// Thread-safe handle for streaming live screen video frames into an active
/// `GeminiLiveSession` from a background capture thread without blocking the
/// reactive action loop.
#[derive(Clone)]
pub struct LiveFrameSender {
    writer: WsWriter,
    protocol: LiveProtocol,
}

impl LiveFrameSender {
    /// Push a raw JPEG video frame into the live stream (non-turn-ending realtime input).
    pub fn send_video_frame(&self, image_b64: &str, mime_type: &str) -> Result<(), String> {
        let msg = match self.protocol {
            LiveProtocol::GeminiBidi => json!({
                "realtimeInput": {
                    "mediaChunks": [{
                        "mimeType": mime_type,
                        "data": image_b64
                    }]
                }
            }),
            LiveProtocol::OpenAiRealtime => json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_image",
                        "image_url": format!("data:{mime_type};base64,{image_b64}")
                    }]
                }
            }),
        };
        send_json_locked(&self.writer, &msg)
    }
}

/// Persistent full-duplex RFC 6455 WebSocket session speaking Gemini Live
/// (`BidiGenerateContent`) or OpenAI Realtime (`/v1/realtime`).
pub struct GeminiLiveSession {
    reader: WsReader,
    writer: WsWriter,
    protocol: LiveProtocol,
    timeout: Duration,
    is_tls: bool,
    closed: bool,
    was_reused: bool,
    pending_drain: bool,
}

impl GeminiLiveSession {
    /// Open a persistent Live/Realtime session, register the `gui_action` tool,
    /// and wait for the session handshake/setup acknowledgment.
    pub fn connect(
        base_url: &str,
        api_key: &str,
        model: &str,
        system_prompt: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let protocol = detect_live_protocol(model, base_url);
        let ws_url = match protocol {
            LiveProtocol::GeminiBidi => build_live_ws_url(base_url, api_key)?,
            LiveProtocol::OpenAiRealtime => build_openai_realtime_ws_url(base_url, model)?,
        };
        let (host, port, path_and_query, is_tls) = parse_ws_url(&ws_url)?;

        let addr = format!("{host}:{port}");
        let connect_timeout = timeout.min(Duration::from_secs(5));
        let tcp = match std::net::ToSocketAddrs::to_socket_addrs(&addr)
            .ok()
            .and_then(|mut it| it.next())
        {
            Some(sock_addr) => TcpStream::connect_timeout(&sock_addr, connect_timeout),
            None => TcpStream::connect(&addr),
        }
        .map_err(|e| format!("Live WS connect to {addr} failed: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(timeout));

        let (reader, writer) = if is_tls {
            // Short read slice on TLS so background LiveFrameSender is never starved
            // while recv_message_text waits for a model response.
            let _ = tcp.set_read_timeout(Some(Duration::from_millis(50)));
            let tls_cfg = tls_client_config()?;
            let server_name = ServerName::try_from(host.clone())
                .map_err(|e| format!("invalid TLS server name '{host}': {e}"))?;
            let conn = ClientConnection::new(tls_cfg, server_name)
                .map_err(|e| format!("TLS client init failed: {e}"))?;
            let shared = Arc::new(Mutex::new(StreamOwned::new(conn, tcp)));
            (WsReader::Tls(Arc::clone(&shared)), WsWriter::Tls(shared))
        } else {
            let _ = tcp.set_read_timeout(Some(timeout));
            let writer_stream = tcp
                .try_clone()
                .map_err(|e| format!("Live WS stream clone failed: {e}"))?;
            (
                WsReader::Plain(tcp),
                WsWriter::Plain(Arc::new(Mutex::new(writer_stream))),
            )
        };

        let mut session = Self {
            reader,
            writer,
            protocol,
            timeout,
            is_tls,
            closed: false,
            was_reused: false,
            pending_drain: false,
        };
        session.perform_handshake(&host, port, &path_and_query, api_key)?;

        match protocol {
            LiveProtocol::GeminiBidi => {
                let model_name = if model.trim().starts_with("models/") {
                    model.trim().to_string()
                } else {
                    format!("models/{}", model.trim())
                };

                let setup_msg = json!({
                    "setup": {
                        "model": model_name,
                        "generationConfig": {
                            "responseModalities": ["AUDIO"]
                        },
                        "outputAudioTranscription": {},
                        "systemInstruction": {
                            "parts": [{ "text": system_prompt }]
                        },
                        "tools": [{
                            "functionDeclarations": [{
                                "name": "gui_action",
                                "description": "Execute a desktop GUI action (or short sequence of actions) on the user's live screen, or finish the task.",
                                "parameters": {
                                    "type": "OBJECT",
                                    "properties": {
                                        "action": {
                                            "type": "STRING",
                                            "description": "One of: click, double_click, right_click, move, drag, type_text, key_press, scroll, wait, sequence, zoom, done, needs_confirmation"
                                        },
                                        "x": {
                                            "type": "INTEGER",
                                            "description": "X coordinate (0..1000 when coord_space='normalized_1000', or physical pixel when coord_space='physical_px')"
                                        },
                                        "y": {
                                            "type": "INTEGER",
                                            "description": "Y coordinate (0..1000 when coord_space='normalized_1000', or physical pixel when coord_space='physical_px')"
                                        },
                                        "to_x": {
                                            "type": "INTEGER",
                                            "description": "Drag destination X coordinate"
                                        },
                                        "to_y": {
                                            "type": "INTEGER",
                                            "description": "Drag destination Y coordinate"
                                        },
                                        "coord_space": {
                                            "type": "STRING",
                                            "description": "Either 'normalized_1000' (0..1000) or 'physical_px'"
                                        },
                                        "text": {
                                            "type": "STRING",
                                            "description": "Text to type for type_text"
                                        },
                                        "keys": {
                                            "type": "ARRAY",
                                            "items": { "type": "STRING" },
                                            "description": "Keys for key_press, e.g. [\"ctrl\", \"a\"] or [\"enter\"]"
                                        },
                                        "steps": {
                                            "type": "ARRAY",
                                            "items": { "type": "OBJECT" },
                                            "description": "Optional list of up to 16 sequential action objects when action='sequence'"
                                        },
                                        "delta_y": {
                                            "type": "INTEGER",
                                            "description": "Scroll amount (negative=down, positive=up)"
                                        },
                                        "ms": {
                                            "type": "INTEGER",
                                            "description": "Wait duration in ms"
                                        },
                                        "summary": {
                                            "type": "STRING",
                                            "description": "Final summary when action='done'"
                                        },
                                        "reason": {
                                            "type": "STRING",
                                            "description": "Short explanation of this step or confirmation reason"
                                        },
                                        "proposed_action": {
                                            "type": "STRING",
                                            "description": "Proposed destructive action when action='needs_confirmation'"
                                        }
                                    },
                                    "required": ["action"]
                                }
                            }]
                        }]
                    }
                });
                session.send_json(&setup_msg)?;
                session.wait_for_setup_complete()?;
            }
            LiveProtocol::OpenAiRealtime => {
                let setup_msg = json!({
                    "type": "session.update",
                    "session": {
                        "modalities": ["text"],
                        "instructions": system_prompt,
                        "tool_choice": "auto",
                        "tools": [{
                            "type": "function",
                            "name": "gui_action",
                            "description": "Execute a desktop GUI action on the user's live screen or finish the task.",
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "action": { "type": "string" },
                                    "x": { "type": "integer" },
                                    "y": { "type": "integer" },
                                    "to_x": { "type": "integer" },
                                    "to_y": { "type": "integer" },
                                    "coord_space": { "type": "string" },
                                    "text": { "type": "string" },
                                    "keys": { "type": "array", "items": { "type": "string" } },
                                    "steps": { "type": "array", "items": { "type": "object" } },
                                    "delta_y": { "type": "integer" },
                                    "ms": { "type": "integer" },
                                    "summary": { "type": "string" },
                                    "reason": { "type": "string" },
                                    "proposed_action": { "type": "string" }
                                },
                                "required": ["action"]
                            }
                        }]
                    }
                });
                session.send_json(&setup_msg)?;
                session.wait_for_setup_complete()?;
            }
        }

        Ok(session)
    }

    /// Return which live protocol this session speaks.
    pub fn protocol(&self) -> LiveProtocol {
        self.protocol
    }

    /// Returns `true` if the session is still open and eligible for warm pool reuse.
    pub fn is_alive(&self) -> bool {
        !self.closed
    }

    /// Returns `true` if this session was taken from the warm `LiveSessionPool`
    /// rather than freshly connected.
    pub fn was_reused(&self) -> bool {
        self.was_reused
    }

    /// Clone a thread-safe video frame sender for background screen streaming.
    pub fn clone_frame_sender(&self) -> LiveFrameSender {
        LiveFrameSender {
            writer: self.writer.clone(),
            protocol: self.protocol,
        }
    }

    /// Drain any pending post-`toolResponse` model turn (`serverContent.turnComplete`)
    /// left over from a prior pooled call before sending a new user turn.
    pub fn ensure_synced(&mut self) -> Result<(), String> {
        if !self.pending_drain {
            return Ok(());
        }
        self.pending_drain = false;
        let prev_timeout = self.timeout;
        let drain_timeout = prev_timeout.min(Duration::from_millis(1200));
        self.timeout = drain_timeout;
        self.reader.set_plain_read_timeout(drain_timeout);

        let deadline = Instant::now() + drain_timeout;
        let res = loop {
            if Instant::now() >= deadline {
                break Err("timed out draining pooled Live session turnComplete".to_string());
            }
            let text = match self.recv_message_text() {
                Ok(t) => t,
                Err(e) => break Err(format!("drain read failed: {e}")),
            };
            let val: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(err) = val.get("error") {
                break Err(format!("Live session error during drain: {err}"));
            }
            if val.get("toolCall").is_some() {
                break Err("unexpected toolCall while draining pooled Live session".to_string());
            }
            if val
                .pointer("/serverContent/turnComplete")
                .and_then(Value::as_bool)
                == Some(true)
            {
                break Ok(());
            }
        };

        self.timeout = prev_timeout;
        self.reader.set_plain_read_timeout(prev_timeout);
        res
    }

    /// Send the goal text turn when the screen is already being streamed continuously
    /// via `LiveFrameSender` (no synchronous screenshot attached to the turn).
    pub fn send_goal_text(&mut self, prompt: &str) -> Result<LiveActionReply, String> {
        self.ensure_synced()?;
        let started = Instant::now();
        match self.protocol {
            LiveProtocol::GeminiBidi => {
                let turn = json!({
                    "clientContent": {
                        "turns": [{
                            "role": "user",
                            "parts": [{ "text": prompt }]
                        }],
                        "turnComplete": true
                    }
                });
                self.send_json(&turn)?;
            }
            LiveProtocol::OpenAiRealtime => {
                self.send_json(&json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": prompt }]
                    }
                }))?;
                self.send_json(&json!({ "type": "response.create" }))?;
            }
        }
        self.wait_for_action_reply(started)
    }

    /// Immediately return `toolResponse` to the Live model WITHOUT taking a synchronous
    /// screenshot — the background `LiveFrameSender` continuously feeds live frames.
    pub fn send_tool_result_only(
        &mut self,
        call_id: Option<&str>,
        result_summary: &str,
    ) -> Result<LiveActionReply, String> {
        let started = Instant::now();
        match self.protocol {
            LiveProtocol::GeminiBidi => {
                if let Some(id) = call_id.filter(|s| !s.is_empty()) {
                    let tool_resp = json!({
                        "toolResponse": {
                            "functionResponses": [{
                                "id": id,
                                "name": "gui_action",
                                "response": {
                                    "result": result_summary,
                                    "next": "Watch the live screen stream and immediately emit the next gui_action, or gui_action(action='done') if complete."
                                }
                            }]
                        }
                    });
                    self.send_json(&tool_resp)?;
                } else {
                    let turn = json!({
                        "clientContent": {
                            "turns": [{
                                "role": "user",
                                "parts": [{ "text": format!("Action executed: {result_summary}. Continue with next gui_action or done.") }]
                            }],
                            "turnComplete": true
                        }
                    });
                    self.send_json(&turn)?;
                }
            }
            LiveProtocol::OpenAiRealtime => {
                if let Some(id) = call_id.filter(|s| !s.is_empty()) {
                    self.send_json(&json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "function_call_output",
                            "call_id": id,
                            "output": result_summary
                        }
                    }))?;
                }
                self.send_json(&json!({ "type": "response.create" }))?;
            }
        }
        self.wait_for_action_reply(started)
    }

    /// Send the first screenshot + goal prompt and wait for the model's `gui_action` tool call.
    pub fn send_initial_frame(
        &mut self,
        image_b64: &str,
        mime_type: &str,
        prompt: &str,
    ) -> Result<LiveActionReply, String> {
        self.ensure_synced()?;
        let started = Instant::now();
        match self.protocol {
            LiveProtocol::GeminiBidi => {
                let turn = json!({
                    "clientContent": {
                        "turns": [{
                            "role": "user",
                            "parts": [
                                { "inlineData": { "mimeType": mime_type, "data": image_b64 } },
                                { "text": prompt }
                            ]
                        }],
                        "turnComplete": true
                    }
                });
                self.send_json(&turn)?;
            }
            LiveProtocol::OpenAiRealtime => {
                self.send_json(&json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {
                                "type": "input_image",
                                "image_url": format!("data:{mime_type};base64,{image_b64}")
                            },
                            { "type": "input_text", "text": prompt }
                        ]
                    }
                }))?;
                self.send_json(&json!({ "type": "response.create" }))?;
            }
        }
        self.wait_for_action_reply(started)
    }

    /// Acknowledge a `toolCall` (e.g. a terminal `done` / `observe` / `locate` call)
    /// without waiting for a model reply or triggering a new response turn.
    /// Call this before returning a session to `LiveSessionPool` so the next
    /// `clientContent` turn is not rejected for leaving an unanswered call ID.
    pub fn send_tool_response_only(
        &mut self,
        call_id: &str,
        name: &str,
        result_json: Value,
    ) -> Result<(), String> {
        let msg = build_tool_response_only_message(self.protocol, call_id, name, result_json);
        self.send_json(&msg)?;
        if self.protocol == LiveProtocol::GeminiBidi {
            self.pending_drain = true;
        }
        Ok(())
    }

    /// Send a fresh post-action screenshot and the `toolResponse` for the prior `gui_action` call,
    /// then wait for the next `gui_action` tool call in the same persistent Live session.
    pub fn send_tool_result_and_frame(
        &mut self,
        call_id: Option<&str>,
        result_summary: &str,
        image_b64: &str,
        mime_type: &str,
        next_prompt: &str,
    ) -> Result<LiveActionReply, String> {
        let started = Instant::now();
        match self.protocol {
            LiveProtocol::GeminiBidi => {
                // Stream the updated screen frame via realtimeInput so it enters the Live
                // model's visual buffer without colliding with the pending toolCall turn,
                // then send toolResponse with both the action outcome and next-step guidance.
                let media_frame = json!({
                    "realtimeInput": {
                        "mediaChunks": [{
                            "mimeType": mime_type,
                            "data": image_b64
                        }]
                    }
                });
                self.send_json(&media_frame)?;

                if let Some(id) = call_id.filter(|s| !s.is_empty()) {
                    let tool_resp = json!({
                        "toolResponse": {
                            "functionResponses": [{
                                "id": id,
                                "name": "gui_action",
                                "response": {
                                    "result": result_summary,
                                    "next_instruction": next_prompt,
                                    "reminder": "Inspect the updated live screen frame. If the goal is NOT yet complete, immediately call gui_action for the next step. Only call gui_action(action='done') once the goal is visibly achieved."
                                }
                            }]
                        }
                    });
                    self.send_json(&tool_resp)?;
                } else {
                    // Fallback if previous turn did not return a toolCall id.
                    let finish_turn = json!({
                        "clientContent": {
                            "turns": [{
                                "role": "user",
                                "parts": [{ "text": format!("Previous action result: {result_summary}. Continue and call gui_action.") }]
                            }],
                            "turnComplete": true
                        }
                    });
                    self.send_json(&finish_turn)?;
                }
            }
            LiveProtocol::OpenAiRealtime => {
                if let Some(id) = call_id.filter(|s| !s.is_empty()) {
                    let output_msg = build_tool_response_only_message(
                        LiveProtocol::OpenAiRealtime,
                        id,
                        "gui_action",
                        json!(result_summary),
                    );
                    self.send_json(&output_msg)?;
                }
                self.send_json(&json!({
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {
                                "type": "input_image",
                                "image_url": format!("data:{mime_type};base64,{image_b64}")
                            },
                            { "type": "input_text", "text": next_prompt }
                        ]
                    }
                }))?;
                self.send_json(&json!({ "type": "response.create" }))?;
            }
        }

        self.wait_for_action_reply(started)
    }

    /// Gracefully close the WebSocket session with status code 1000.
    pub fn close(mut self) {
        if !self.closed {
            let _ = self.send_frame(0x8, &1000u16.to_be_bytes());
            self.closed = true;
        }
    }

    fn perform_handshake(
        &mut self,
        host: &str,
        port: u16,
        path_and_query: &str,
        api_key: &str,
    ) -> Result<(), String> {
        let nonce_bytes = *uuid::Uuid::new_v4().as_bytes();
        let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce_bytes);
        let expected_accept = compute_ws_accept(&ws_key);

        let is_default_port = (self.is_tls && port == 443) || (!self.is_tls && port == 80);
        let host_header = if is_default_port {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };

        let mut req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        if !api_key.trim().is_empty() {
            req.push_str(&format!("Authorization: Bearer {}\r\n", api_key.trim()));
        }
        if self.protocol == LiveProtocol::OpenAiRealtime {
            req.push_str("OpenAI-Beta: realtime=v1\r\n");
        }
        req.push_str("\r\n");

        self.writer
            .write_all_flushed(req.as_bytes())
            .map_err(|e| format!("WS handshake write failed: {e}"))?;

        let header_bytes = read_http_headers_ws(&mut self.reader, self.timeout)?;
        let header_str = String::from_utf8_lossy(&header_bytes);
        let mut lines = header_str.lines();
        let status_line = lines.next().unwrap_or("");
        if !status_line.contains(" 101 ") {
            return Err(format!("Live WS handshake rejected: {status_line}"));
        }

        let mut accept_header: Option<String> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    accept_header = Some(v.trim().to_string());
                }
            }
        }
        if let Some(got) = accept_header {
            if got != expected_accept {
                return Err(format!(
                    "WS Sec-WebSocket-Accept mismatch: expected {expected_accept}, got {got}"
                ));
            }
        }
        Ok(())
    }

    fn wait_for_setup_complete(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + self.timeout;
        while Instant::now() < deadline {
            let text = self.recv_message_text()?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| format!("invalid JSON from Live setup: {e} (raw: {text})"))?;
            if let Some(err) = val.get("error") {
                return Err(format!("Live setup error: {err}"));
            }
            match self.protocol {
                LiveProtocol::GeminiBidi => {
                    if val.get("setupComplete").is_some() {
                        return Ok(());
                    }
                }
                LiveProtocol::OpenAiRealtime => {
                    if let Some(ev_type) = val.get("type").and_then(Value::as_str) {
                        if ev_type == "session.updated" {
                            return Ok(());
                        }
                        if ev_type == "error" {
                            return Err(format!("OpenAI Realtime setup error: {val}"));
                        }
                    }
                }
            }
        }
        Err("timed out waiting for Live session setup acknowledgment".to_string())
    }

    fn wait_for_action_reply(&mut self, started: Instant) -> Result<LiveActionReply, String> {
        let deadline = Instant::now() + self.timeout;
        let mut transcript = String::new();
        let mut model_text = String::new();

        while Instant::now() < deadline {
            let text = self.recv_message_text()?;
            let val: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };

            if let Some(err) = val.get("error") {
                return Err(format!("Live session error: {err}"));
            }

            match self.protocol {
                LiveProtocol::GeminiBidi => {
                    if let Some(calls) = val
                        .get("toolCall")
                        .and_then(|tc| tc.get("functionCalls"))
                        .and_then(Value::as_array)
                    {
                        if let Some(first) = calls.first() {
                            // Auto-acknowledge any extra calls in single-action mode so
                            // the Gemini Live session never stalls waiting on unanswered IDs.
                            for extra in calls.iter().skip(1) {
                                if let Some(extra_id) = extra
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    let extra_name = extra
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("gui_action");
                                    let ack = build_tool_response_only_message(
                                        LiveProtocol::GeminiBidi,
                                        extra_id,
                                        extra_name,
                                        json!({"status": "skipped_single_action_mode"}),
                                    );
                                    let _ = self.send_json(&ack);
                                }
                            }
                            let call_id = first
                                .get("id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let args = first.get("args").cloned().unwrap_or_else(|| json!({}));
                            return Ok(LiveActionReply {
                                call_id,
                                args,
                                latency_ms: started.elapsed().as_millis() as u64,
                                raw_transcript: (!transcript.trim().is_empty())
                                    .then(|| transcript.trim().to_string()),
                            });
                        }
                    }

                    if let Some(sc) = val.get("serverContent") {
                        if let Some(t) = sc
                            .get("outputTranscription")
                            .and_then(|o| o.get("text"))
                            .and_then(Value::as_str)
                        {
                            transcript.push_str(t);
                        }
                        if let Some(parts) = sc
                            .get("modelTurn")
                            .and_then(|mt| mt.get("parts"))
                            .and_then(Value::as_array)
                        {
                            for p in parts {
                                if let Some(t) = p.get("text").and_then(Value::as_str) {
                                    model_text.push_str(t);
                                }
                            }
                        }
                        if sc
                            .get("turnComplete")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            let combined = if !model_text.trim().is_empty() {
                                model_text.trim().to_string()
                            } else {
                                transcript.trim().to_string()
                            };
                            if let Ok(parsed_json) = serde_json::from_str::<Value>(&combined) {
                                if parsed_json.is_object() {
                                    return Ok(LiveActionReply {
                                        call_id: None,
                                        args: parsed_json,
                                        latency_ms: started.elapsed().as_millis() as u64,
                                        raw_transcript: (!combined.is_empty()).then_some(combined),
                                    });
                                }
                            }
                            return Ok(LiveActionReply {
                                call_id: None,
                                args: json!({
                                    "action": "done",
                                    "summary": if combined.is_empty() {
                                        "Live model completed turn without calling gui_action".to_string()
                                    } else {
                                        combined.clone()
                                    }
                                }),
                                latency_ms: started.elapsed().as_millis() as u64,
                                raw_transcript: (!combined.is_empty()).then_some(combined),
                            });
                        }
                    }
                }
                LiveProtocol::OpenAiRealtime => {
                    let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                    match ev_type {
                        "error" => {
                            return Err(format!("OpenAI Realtime error: {val}"));
                        }
                        "response.text.delta"
                        | "response.output_text.delta"
                        | "response.audio_transcript.delta" => {
                            if let Some(d) = val.get("delta").and_then(Value::as_str) {
                                transcript.push_str(d);
                            }
                        }
                        "response.function_call_arguments.done" => {
                            let call_id = val
                                .get("call_id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned);
                            let args = val
                                .get("arguments")
                                .and_then(Value::as_str)
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| json!({}));
                            return Ok(LiveActionReply {
                                call_id,
                                args,
                                latency_ms: started.elapsed().as_millis() as u64,
                                raw_transcript: (!transcript.trim().is_empty())
                                    .then(|| transcript.trim().to_string()),
                            });
                        }
                        "response.done" => {
                            if let Some(outputs) = val
                                .get("response")
                                .and_then(|r| r.get("output"))
                                .and_then(Value::as_array)
                            {
                                for item in outputs {
                                    if item.get("type").and_then(Value::as_str)
                                        == Some("function_call")
                                    {
                                        let call_id = item
                                            .get("call_id")
                                            .and_then(Value::as_str)
                                            .map(ToOwned::to_owned);
                                        let args = item
                                            .get("arguments")
                                            .and_then(Value::as_str)
                                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                            .unwrap_or_else(|| json!({}));
                                        return Ok(LiveActionReply {
                                            call_id,
                                            args,
                                            latency_ms: started.elapsed().as_millis() as u64,
                                            raw_transcript: (!transcript.trim().is_empty())
                                                .then(|| transcript.trim().to_string()),
                                        });
                                    }
                                }
                            }
                            let combined = transcript.trim().to_string();
                            if let Ok(parsed_json) = serde_json::from_str::<Value>(&combined) {
                                if parsed_json.is_object() {
                                    return Ok(LiveActionReply {
                                        call_id: None,
                                        args: parsed_json,
                                        latency_ms: started.elapsed().as_millis() as u64,
                                        raw_transcript: (!combined.is_empty()).then_some(combined),
                                    });
                                }
                            }
                            return Ok(LiveActionReply {
                                call_id: None,
                                args: json!({
                                    "action": "done",
                                    "summary": if combined.is_empty() {
                                        "OpenAI Realtime completed response without calling gui_action".to_string()
                                    } else {
                                        combined.clone()
                                    }
                                }),
                                latency_ms: started.elapsed().as_millis() as u64,
                                raw_transcript: (!combined.is_empty()).then_some(combined),
                            });
                        }
                        _ => {}
                    }
                }
            }
        }

        Err("timed out waiting for Live toolCall response".to_string())
    }

    fn send_json(&mut self, value: &Value) -> Result<(), String> {
        send_json_locked(&self.writer, value)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        send_frame_locked(&self.writer, opcode, payload)
    }

    fn recv_message_text(&mut self) -> Result<String, String> {
        let deadline = Instant::now() + self.timeout;
        let mut assembled: Vec<u8> = Vec::new();
        let mut in_fragment = false;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("WS read timed out waiting for frame".to_string());
            }
            let mut hdr = [0u8; 2];
            self.reader
                .read_exact_timeout(&mut hdr, remaining)
                .map_err(|e| format!("WS frame header read failed: {e}"))?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as u64;

            if len == 126 {
                let mut ext = [0u8; 2];
                let rem = deadline.saturating_duration_since(Instant::now());
                self.reader
                    .read_exact_timeout(&mut ext, rem)
                    .map_err(|e| format!("WS ext16 read failed: {e}"))?;
                len = u16::from_be_bytes(ext) as u64;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                let rem = deadline.saturating_duration_since(Instant::now());
                self.reader
                    .read_exact_timeout(&mut ext, rem)
                    .map_err(|e| format!("WS ext64 read failed: {e}"))?;
                len = u64::from_be_bytes(ext);
            }

            if len > 16 * 1024 * 1024 {
                return Err(format!("WS frame exceeds 16 MiB safety cap ({len} bytes)"));
            }

            let mask_key = if masked {
                let mut k = [0u8; 4];
                let rem = deadline.saturating_duration_since(Instant::now());
                self.reader
                    .read_exact_timeout(&mut k, rem)
                    .map_err(|e| format!("WS mask read failed: {e}"))?;
                Some(k)
            } else {
                None
            };

            let mut payload = vec![0u8; len as usize];
            if !payload.is_empty() {
                let rem = deadline.saturating_duration_since(Instant::now());
                self.reader
                    .read_exact_timeout(&mut payload, rem)
                    .map_err(|e| format!("WS payload read failed: {e}"))?;
            }
            if let Some(mask) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }

            match opcode {
                0x8 => {
                    self.closed = true;
                    let (code, reason) = if payload.len() >= 2 {
                        let c = u16::from_be_bytes([payload[0], payload[1]]);
                        let r = String::from_utf8_lossy(&payload[2..]).to_string();
                        (c, r)
                    } else {
                        (1005, String::new())
                    };
                    return Err(format!("Gemini Live WS closed (code={code}): {reason}"));
                }
                0x9 => {
                    // Ping -> respond with Pong
                    self.send_frame(0xA, &payload)?;
                    continue;
                }
                0xA => {
                    // Pong -> ignore
                    continue;
                }
                0x1 | 0x2 => {
                    assembled.clear();
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(assembled)
                            .map_err(|e| format!("WS frame is not valid UTF-8 JSON: {e}"));
                    }
                    in_fragment = true;
                }
                0x0 => {
                    if !in_fragment {
                        return Err("unexpected WS continuation frame".to_string());
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(assembled)
                            .map_err(|e| format!("WS fragmented frame is not valid UTF-8: {e}"));
                    }
                }
                other => {
                    return Err(format!("unsupported WS opcode 0x{other:x}"));
                }
            }
        }
    }
}

impl Drop for GeminiLiveSession {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.send_frame(0x8, &1000u16.to_be_bytes());
            self.closed = true;
        }
    }
}

fn build_tool_response_only_message(
    protocol: LiveProtocol,
    call_id: &str,
    name: &str,
    result_json: Value,
) -> Value {
    match protocol {
        LiveProtocol::GeminiBidi => json!({
            "toolResponse": {
                "functionResponses": [{
                    "id": call_id,
                    "name": name,
                    "response": result_json
                }]
            }
        }),
        LiveProtocol::OpenAiRealtime => {
            let output = match result_json {
                Value::String(s) => s,
                other => other.to_string(),
            };
            json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output
                }
            })
        }
    }
}

fn send_json_locked(writer: &WsWriter, value: &Value) -> Result<(), String> {
    let payload =
        serde_json::to_vec(value).map_err(|e| format!("WS JSON serialize failed: {e}"))?;
    send_frame_locked(writer, 0x1, &payload)
}

fn send_frame_locked(writer: &WsWriter, opcode: u8, payload: &[u8]) -> Result<(), String> {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0F));

    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }

    let mask_uuid = *uuid::Uuid::new_v4().as_bytes();
    let mask = [mask_uuid[0], mask_uuid[1], mask_uuid[2], mask_uuid[3]];
    frame.extend_from_slice(&mask);

    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i & 3]);
    }

    writer
        .write_all_flushed(&frame)
        .map_err(|e| format!("WS frame write failed: {e}"))
}

fn parse_ws_url(url: &str) -> Result<(String, u16, String, bool), String> {
    let (is_tls, default_port, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, 443u16, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, 80u16, r)
    } else {
        return Err(format!("expected ws:// or wss:// URL, got {url}"));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port_num = p
                .parse::<u16>()
                .map_err(|_| format!("invalid port '{p}' in {url}"))?;
            (h.to_string(), port_num)
        }
        None => (authority.to_string(), default_port),
    };
    if host.is_empty() {
        return Err(format!("empty host in {url}"));
    }
    Ok((host, port, path_and_query.to_string(), is_tls))
}

fn read_http_headers_ws(reader: &mut WsReader, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(512);
    // Use TcpStream::peek for plain sockets to read headers in chunks without
    // consuming any WebSocket frame bytes that may follow `\r\n\r\n`.
    if let WsReader::Plain(stream) = reader {
        let mut peek_buf = [0u8; 4096];
        while buf.len() < 16384 {
            let n = stream
                .peek(&mut peek_buf)
                .map_err(|e| format!("WS handshake response peek failed: {e}"))?;
            if n == 0 {
                return Err("WS handshake response read failed: unexpected EOF".to_string());
            }
            let prev_len = buf.len();
            let mut probe = Vec::with_capacity(prev_len + n);
            probe.extend_from_slice(&buf);
            probe.extend_from_slice(&peek_buf[..n]);
            if let Some(pos) = probe.windows(4).position(|w| w == b"\r\n\r\n") {
                let to_consume = (pos + 4).saturating_sub(prev_len);
                let mut exact = vec![0u8; to_consume];
                stream
                    .read_exact(&mut exact)
                    .map_err(|e| format!("WS handshake response read failed: {e}"))?;
                buf.extend_from_slice(&exact);
                return Ok(buf);
            }
            let to_consume = n.min(16384 - prev_len);
            let mut exact = vec![0u8; to_consume];
            stream
                .read_exact(&mut exact)
                .map_err(|e| format!("WS handshake response read failed: {e}"))?;
            buf.extend_from_slice(&exact);
        }
        return Err("WS handshake response headers exceeded 16 KiB".to_string());
    }

    let mut byte = [0u8; 1];
    while buf.len() < 16384 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("WS handshake response timed out".to_string());
        }
        reader
            .read_exact_timeout(&mut byte, remaining)
            .map_err(|e| format!("WS handshake response read failed: {e}"))?;
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            return Ok(buf);
        }
    }
    Err("WS handshake response headers exceeded 16 KiB".to_string())
}

#[allow(dead_code)]
fn read_http_headers(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < 16384 {
        reader
            .read_exact(&mut byte)
            .map_err(|e| format!("WS handshake response read failed: {e}"))?;
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            return Ok(buf);
        }
    }
    Err("WS handshake response headers exceeded 16 KiB".to_string())
}

// ---------------------------------------------------------------------------
// Warm WebSocket Session Pool (zero handshake overhead on consecutive turns)
// ---------------------------------------------------------------------------

const DEFAULT_LIVE_POOL_IDLE_TTL: Duration = Duration::from_secs(90);

fn hash_str(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LivePoolKey {
    protocol: u8,
    endpoint_url: String,
    model: String,
    system_prompt_hash: u64,
    api_key_hash: u64,
}

impl LivePoolKey {
    fn new(
        protocol: LiveProtocol,
        base_url: &str,
        model: &str,
        system_prompt: &str,
        api_key: &str,
    ) -> Self {
        Self {
            protocol: match protocol {
                LiveProtocol::GeminiBidi => 1,
                LiveProtocol::OpenAiRealtime => 2,
            },
            endpoint_url: base_url.trim().trim_end_matches('/').to_string(),
            model: model.trim().to_string(),
            system_prompt_hash: hash_str(system_prompt),
            api_key_hash: hash_str(api_key.trim()),
        }
    }
}

struct PooledLiveSession {
    session: GeminiLiveSession,
    returned_at: Instant,
}

pub struct LiveSessionPool {
    entries: Mutex<HashMap<LivePoolKey, PooledLiveSession>>,
    idle_ttl: Duration,
}

impl LiveSessionPool {
    pub fn new(idle_ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            idle_ttl,
        }
    }

    pub fn take(
        &self,
        base_url: &str,
        model: &str,
        system_prompt: &str,
        api_key: &str,
    ) -> Option<GeminiLiveSession> {
        let protocol = detect_live_protocol(model, base_url);
        let key = LivePoolKey::new(protocol, base_url, model, system_prompt, api_key);
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, v| v.returned_at.elapsed() <= self.idle_ttl && v.session.is_alive());
        guard.remove(&key).map(|mut entry| {
            entry.session.was_reused = true;
            entry.session
        })
    }

    pub fn put(
        &self,
        base_url: &str,
        model: &str,
        system_prompt: &str,
        api_key: &str,
        session: GeminiLiveSession,
    ) {
        if !session.is_alive() {
            return;
        }
        let protocol = session.protocol();
        let key = LivePoolKey::new(protocol, base_url, model, system_prompt, api_key);
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, v| v.returned_at.elapsed() <= self.idle_ttl && v.session.is_alive());
        guard.insert(
            key,
            PooledLiveSession {
                session,
                returned_at: Instant::now(),
            },
        );
    }

    pub fn clear(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.clear();
    }

    pub fn len(&self) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, v| v.returned_at.elapsed() <= self.idle_ttl && v.session.is_alive());
        guard.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn live_session_pool() -> &'static LiveSessionPool {
    static POOL: OnceLock<LiveSessionPool> = OnceLock::new();
    POOL.get_or_init(|| LiveSessionPool::new(DEFAULT_LIVE_POOL_IDLE_TTL))
}

/// Take a warm pooled `GeminiLiveSession` for `(base_url, model, system_prompt, api_key)`
/// if one is alive and within the 90s idle TTL, or establish a fresh session otherwise.
/// Returns `(session, reused_from_pool)`.
pub fn take_or_connect_live_session(
    base_url: &str,
    api_key: &str,
    model: &str,
    system_prompt: &str,
    timeout: Duration,
) -> Result<(GeminiLiveSession, bool), String> {
    if let Some(session) = live_session_pool().take(base_url, model, system_prompt, api_key) {
        return Ok((session, true));
    }
    let session = GeminiLiveSession::connect(base_url, api_key, model, system_prompt, timeout)?;
    Ok((session, false))
}

/// Return a healthy `GeminiLiveSession` to the warm pool for zero-handshake reuse.
pub fn return_live_session(
    base_url: &str,
    model: &str,
    system_prompt: &str,
    api_key: &str,
    session: GeminiLiveSession,
) {
    live_session_pool().put(base_url, model, system_prompt, api_key, session);
}

/// Drop all warm pooled Live sessions.
pub fn clear_live_session_pool() {
    live_session_pool().clear();
}

/// Return the number of warm pooled Live sessions currently alive.
pub fn live_session_pool_len() -> usize {
    live_session_pool().len()
}

/// Compute RFC 6455 `Sec-WebSocket-Accept` = `base64(SHA1(key + GUID))`.
pub fn compute_ws_accept(ws_key: &str) -> String {
    let mut input = Vec::with_capacity(ws_key.len() + WS_GUID.len());
    input.extend_from_slice(ws_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1_digest(&input);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Minimal pure-Rust SHA-1 (RFC 3174) used solely for RFC 6455 `Sec-WebSocket-Accept`.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn detects_gemini_live_models() {
        assert!(is_gemini_live_model("gemini-3.8-live"));
        assert!(is_gemini_live_model("gemini-3.8-live-extended-thinking"));
        assert!(is_gemini_live_model("gemini-live-1"));
        assert!(is_gemini_live_model("gemini-3.1-flash-live-preview"));
        assert!(is_gemini_live_model(
            "gemini-robotics-er-2-streaming-preview"
        ));
        assert!(!is_gemini_live_model("gemini-3.8-flash"));
        assert!(!is_gemini_live_model("qwen3-vl-4b-q4km"));
    }

    #[test]
    fn detects_openai_realtime_and_live_stream_models() {
        assert!(is_openai_realtime_model("gpt-4o-realtime-preview"));
        assert!(is_openai_realtime_model("gpt-realtime"));
        assert!(is_openai_realtime_model("gpt-realtime-mini"));
        assert!(!is_openai_realtime_model("gpt-4o"));
        assert!(!is_openai_realtime_model("gemini-3.1-flash-live-preview"));

        assert!(is_live_stream_model("gpt-realtime"));
        assert!(is_live_stream_model("gemini-3.1-flash-live-preview"));
        assert!(!is_live_stream_model("gpt-4o"));
        assert!(!is_live_stream_model("gemini-3.8-flash"));

        assert_eq!(
            detect_live_protocol("gpt-realtime", "http://127.0.0.1:2048/v1"),
            LiveProtocol::OpenAiRealtime
        );
        assert_eq!(
            detect_live_protocol("gemini-3.1-flash-live-preview", "http://127.0.0.1:2048/v1"),
            LiveProtocol::GeminiBidi
        );
    }

    #[test]
    fn builds_openai_realtime_ws_urls() {
        assert_eq!(
            build_openai_realtime_ws_url("http://127.0.0.1:8080/v1", "gpt-realtime").unwrap(),
            "ws://127.0.0.1:8080/v1/realtime?model=gpt-realtime"
        );
        assert_eq!(
            build_openai_realtime_ws_url("http://127.0.0.1:8080", "gpt-4o-realtime-preview")
                .unwrap(),
            "ws://127.0.0.1:8080/v1/realtime?model=gpt-4o-realtime-preview"
        );
        assert_eq!(
            build_openai_realtime_ws_url("ws://127.0.0.1:8080/v1/realtime", "gpt-realtime")
                .unwrap(),
            "ws://127.0.0.1:8080/v1/realtime?model=gpt-realtime"
        );
    }

    #[test]
    fn builds_live_ws_urls() {
        assert_eq!(
            build_live_ws_url("http://127.0.0.1:2048/v1", "sk-test").unwrap(),
            "ws://127.0.0.1:2048/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=sk-test"
        );
        assert_eq!(
            build_live_ws_url("http://127.0.0.1:2048", "sk-test").unwrap(),
            "ws://127.0.0.1:2048/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=sk-test"
        );
        assert_eq!(
            build_live_ws_url("ws://127.0.0.1:2048/v1/live", "sk-test").unwrap(),
            "ws://127.0.0.1:2048/v1/live?key=sk-test"
        );
        assert_eq!(
            build_live_ws_url("https://generativelanguage.googleapis.com/v1", "AIza-test")
                .unwrap(),
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=AIza-test"
        );
        assert_eq!(
            build_openai_realtime_ws_url("https://api.openai.com/v1", "gpt-realtime").unwrap(),
            "wss://api.openai.com/v1/realtime?model=gpt-realtime"
        );
        let (h, p, pq, tls) = parse_ws_url("wss://example.com/ws/test?k=1").unwrap();
        assert_eq!(
            (h.as_str(), p, pq.as_str(), tls),
            ("example.com", 443, "/ws/test?k=1", true)
        );
        let (h2, p2, pq2, tls2) = parse_ws_url("ws://127.0.0.1:2048/ws").unwrap();
        assert_eq!(
            (h2.as_str(), p2, pq2.as_str(), tls2),
            ("127.0.0.1", 2048, "/ws", false)
        );
    }

    #[test]
    fn rfc6455_ws_accept_vector() {
        assert_eq!(
            compute_ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    fn read_masked_client_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).unwrap();
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        assert!(masked, "RFC 6455 requires client frames to be masked");
        let mut len = (hdr[1] & 0x7F) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).unwrap();
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).unwrap();
            len = u64::from_be_bytes(ext);
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len as usize];
        stream.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        (opcode, payload)
    }

    fn write_server_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        stream.write_all(&frame).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn loopback_live_session_multi_turn_tool_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hdr_bytes = read_http_headers(&mut sock).unwrap();
            let hdr_str = String::from_utf8_lossy(&hdr_bytes);
            let key = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = compute_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();

            // 1. Expect setup
            let (op, setup_bytes) = read_masked_client_frame(&mut sock);
            assert_eq!(op, 0x1);
            let setup: Value = serde_json::from_slice(&setup_bytes).unwrap();
            assert_eq!(setup["setup"]["model"], "models/gemini-3.8-live");
            write_server_frame(&mut sock, 0x2, br#"{"setupComplete":{}}"#);

            // 2. Expect initial frame turn -> reply with toolCall #1
            let (_op, turn1) = read_masked_client_frame(&mut sock);
            let t1: Value = serde_json::from_slice(&turn1).unwrap();
            assert!(t1["clientContent"]["turns"][0]["parts"][0]["inlineData"]["data"].is_string());
            let tc1 = json!({
                "toolCall": {
                    "functionCalls": [{
                        "id": "call_1",
                        "name": "gui_action",
                        "args": { "action": "click", "x": 320, "y": 240, "coord_space": "physical_px" }
                    }]
                }
            });
            write_server_frame(&mut sock, 0x2, tc1.to_string().as_bytes());

            // 3. Expect follow-up realtimeInput frame + toolResponse -> reply with toolCall #2 (done)
            let (_op, f2) = read_masked_client_frame(&mut sock);
            let f2_val: Value = serde_json::from_slice(&f2).unwrap();
            assert_eq!(f2_val["realtimeInput"]["mediaChunks"][0]["data"], "BBBB");

            let (_op, tr) = read_masked_client_frame(&mut sock);
            let tr_val: Value = serde_json::from_slice(&tr).unwrap();
            assert_eq!(
                tr_val["toolResponse"]["functionResponses"][0]["id"],
                "call_1"
            );

            let tc2 = json!({
                "toolCall": {
                    "functionCalls": [{
                        "id": "call_2",
                        "name": "gui_action",
                        "args": { "action": "done", "summary": "Clicked target" }
                    }]
                }
            });
            write_server_frame(&mut sock, 0x2, tc2.to_string().as_bytes());
        });

        let mut session = GeminiLiveSession::connect(
            &format!("http://127.0.0.1:{port}/v1"),
            "sk-test",
            "gemini-3.8-live",
            "Test system prompt",
            Duration::from_secs(5),
        )
        .unwrap();

        let r1 = session
            .send_initial_frame("AAAA", "image/jpeg", "Click button 5")
            .unwrap();
        assert_eq!(r1.call_id.as_deref(), Some("call_1"));
        assert_eq!(r1.args["action"], "click");
        assert_eq!(r1.args["x"], 320);

        let r2 = session
            .send_tool_result_and_frame(
                r1.call_id.as_deref(),
                "clicked (320, 240)",
                "BBBB",
                "image/jpeg",
                "Verify result",
            )
            .unwrap();
        assert_eq!(r2.call_id.as_deref(), Some("call_2"));
        assert_eq!(r2.args["action"], "done");

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn loopback_openai_realtime_streaming_session() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let hdr_bytes = read_http_headers(&mut sock).unwrap();
            let hdr_str = String::from_utf8_lossy(&hdr_bytes);
            assert!(
                hdr_str.contains("/v1/realtime?model=gpt-realtime"),
                "unexpected request line: {hdr_str}"
            );
            assert!(
                hdr_str
                    .to_ascii_lowercase()
                    .contains("openai-beta: realtime=v1"),
                "missing OpenAI-Beta header: {hdr_str}"
            );
            let key = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = compute_ws_accept(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();

            // 1. Expect session.update -> respond with session.created + session.updated
            let (_op, setup_bytes) = read_masked_client_frame(&mut sock);
            let setup: Value = serde_json::from_slice(&setup_bytes).unwrap();
            assert_eq!(setup["type"], "session.update");
            write_server_frame(
                &mut sock,
                0x1,
                br#"{"type":"session.created","session":{"id":"sess_1"}}"#,
            );
            write_server_frame(
                &mut sock,
                0x1,
                br#"{"type":"session.updated","session":{"id":"sess_1"}}"#,
            );

            // 2. Expect streamed video frame from LiveFrameSender
            let (_op, frame_bytes) = read_masked_client_frame(&mut sock);
            let frame_val: Value = serde_json::from_slice(&frame_bytes).unwrap();
            assert_eq!(frame_val["type"], "conversation.item.create");
            assert_eq!(frame_val["item"]["content"][0]["type"], "input_image");

            // 3. Expect goal text + response.create -> return function_call_arguments.done
            let (_op, goal_bytes) = read_masked_client_frame(&mut sock);
            let goal_val: Value = serde_json::from_slice(&goal_bytes).unwrap();
            assert_eq!(goal_val["item"]["content"][0]["type"], "input_text");
            let (_op, rc1) = read_masked_client_frame(&mut sock);
            let rc1_val: Value = serde_json::from_slice(&rc1).unwrap();
            assert_eq!(rc1_val["type"], "response.create");

            let fc1 = json!({
                "type": "response.function_call_arguments.done",
                "call_id": "call_rt_1",
                "name": "gui_action",
                "arguments": "{\"action\":\"click\",\"x\":500,\"y\":400,\"coord_space\":\"normalized_1000\"}"
            });
            write_server_frame(&mut sock, 0x1, fc1.to_string().as_bytes());

            // 4. Expect function_call_output + response.create -> return done via response.done
            let (_op, out_bytes) = read_masked_client_frame(&mut sock);
            let out_val: Value = serde_json::from_slice(&out_bytes).unwrap();
            assert_eq!(out_val["item"]["type"], "function_call_output");
            assert_eq!(out_val["item"]["call_id"], "call_rt_1");
            let (_op, rc2) = read_masked_client_frame(&mut sock);
            let rc2_val: Value = serde_json::from_slice(&rc2).unwrap();
            assert_eq!(rc2_val["type"], "response.create");

            let done_ev = json!({
                "type": "response.done",
                "response": {
                    "output": [{
                        "type": "function_call",
                        "call_id": "call_rt_2",
                        "name": "gui_action",
                        "arguments": "{\"action\":\"done\",\"summary\":\"Realtime task finished\"}"
                    }]
                }
            });
            write_server_frame(&mut sock, 0x1, done_ev.to_string().as_bytes());
        });

        let mut session = GeminiLiveSession::connect(
            &format!("http://127.0.0.1:{port}/v1"),
            "sk-rt",
            "gpt-realtime",
            "Test system prompt",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(session.protocol(), LiveProtocol::OpenAiRealtime);

        let sender = session.clone_frame_sender();
        sender.send_video_frame("FRAME1", "image/jpeg").unwrap();

        let r1 = session.send_goal_text("Click center button").unwrap();
        assert_eq!(r1.call_id.as_deref(), Some("call_rt_1"));
        assert_eq!(r1.args["action"], "click");
        assert_eq!(r1.args["x"], 500);

        let r2 = session
            .send_tool_result_only(r1.call_id.as_deref(), "clicked (500, 400)")
            .unwrap();
        assert_eq!(r2.call_id.as_deref(), Some("call_rt_2"));
        assert_eq!(r2.args["action"], "done");
        assert_eq!(r2.args["summary"], "Realtime task finished");
        assert!(!session.was_reused());

        session.close();
        server.join().unwrap();
    }

    #[test]
    fn live_pool_key_differentiates_system_prompt_and_api_key() {
        let base = LivePoolKey::new(
            LiveProtocol::GeminiBidi,
            "http://127.0.0.1:2048/v1",
            "gemini-3.8-live",
            "Prompt A",
            "sk-1",
        );
        let same = LivePoolKey::new(
            LiveProtocol::GeminiBidi,
            "http://127.0.0.1:2048/v1/",
            "gemini-3.8-live",
            "Prompt A",
            " sk-1 ",
        );
        let diff_prompt = LivePoolKey::new(
            LiveProtocol::GeminiBidi,
            "http://127.0.0.1:2048/v1",
            "gemini-3.8-live",
            "Prompt B",
            "sk-1",
        );
        let diff_key = LivePoolKey::new(
            LiveProtocol::GeminiBidi,
            "http://127.0.0.1:2048/v1",
            "gemini-3.8-live",
            "Prompt A",
            "sk-2",
        );
        assert_eq!(base, same);
        assert_ne!(base, diff_prompt);
        assert_ne!(base, diff_key);
    }

    #[test]
    fn openai_realtime_tool_response_json_format() {
        let msg = build_tool_response_only_message(
            LiveProtocol::OpenAiRealtime,
            "call_123",
            "gui_action",
            json!({ "status": "ok" }),
        );
        assert_eq!(msg["type"], "conversation.item.create");
        assert_eq!(msg["item"]["type"], "function_call_output");
        assert_eq!(msg["item"]["call_id"], "call_123");
        assert_eq!(msg["item"]["output"], r#"{"status":"ok"}"#);

        let str_msg = build_tool_response_only_message(
            LiveProtocol::OpenAiRealtime,
            "call_456",
            "gui_action",
            json!("done"),
        );
        assert_eq!(str_msg["item"]["output"], "done");
    }

    #[test]
    fn gemini_bidi_tool_response_json_format() {
        let msg = build_tool_response_only_message(
            LiveProtocol::GeminiBidi,
            "call_g1",
            "gui_action",
            json!({ "status": "skipped_single_action_mode" }),
        );
        assert_eq!(msg["toolResponse"]["functionResponses"][0]["id"], "call_g1");
        assert_eq!(
            msg["toolResponse"]["functionResponses"][0]["name"],
            "gui_action"
        );
        assert_eq!(
            msg["toolResponse"]["functionResponses"][0]["response"]["status"],
            "skipped_single_action_mode"
        );
    }
}
