//! Lightweight, zero-extra-dependency RFC 6455 WebSocket client (`ws://`)
//! and Gemini Live `BidiGenerateContent` persistent session driver for `gui_agent`.
//!
//! Designed specifically for local/LAN Gemini Live proxies (e.g. `aistudio2api` on
//! `http://127.0.0.1:2048`) where Live models (`gemini-3.8-live`, `gemini-live-1`,
//! `gemini-3.1-flash-live-preview`, etc.) only support `bidiGenerateContent` over
//! WebSocket rather than `/v1/chat/completions`.

use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BIDI_WS_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

/// Returns `true` when the configured model ID is a Gemini Live / Bidi streaming model
/// that must be invoked via `BidiGenerateContent` WebSocket instead of HTTP chat completions.
pub fn is_gemini_live_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("-live")
        || lower.contains("live-")
        || lower.ends_with("live")
        || lower.contains("robotics-er-2-streaming")
}

/// Derive the `ws://` `BidiGenerateContent` URL from an OpenAI-style `base_url`
/// (e.g. `http://127.0.0.1:2048/v1` -> `ws://127.0.0.1:2048/ws/...BidiGenerateContent?key=...`).
pub fn build_live_ws_url(base_url: &str, api_key: &str) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Gemini Live base_url is empty".to_string());
    }

    if trimmed.starts_with("wss://") || trimmed.starts_with("https://") {
        return Err(
            "Direct TLS WebSocket (wss:// / https://) is not supported by the built-in \
             ws:// client; point GUI Agent API base_url to a local proxy (e.g. http://127.0.0.1:2048/v1)."
                .to_string(),
        );
    }

    if let Some(rest) = trimmed.strip_prefix("ws://") {
        if rest.contains("BidiGenerateContent") || rest.contains("/v1/live") {
            if api_key.trim().is_empty() || trimmed.contains("key=") {
                return Ok(trimmed.to_string());
            }
            let sep = if trimmed.contains('?') { '&' } else { '?' };
            return Ok(format!("{trimmed}{sep}key={}", api_key.trim()));
        }
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid ws:// base_url: {base_url}"));
        }
        return Ok(format_ws_url(authority, api_key));
    }

    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(format!("invalid http:// base_url: {base_url}"));
        }
        return Ok(format_ws_url(authority, api_key));
    }

    // Bare host:port fallback
    let authority = trimmed.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("invalid base_url: {base_url}"));
    }
    Ok(format_ws_url(authority, api_key))
}

fn format_ws_url(authority: &str, api_key: &str) -> String {
    let key = api_key.trim();
    if key.is_empty() {
        format!("ws://{authority}{BIDI_WS_PATH}")
    } else {
        format!("ws://{authority}{BIDI_WS_PATH}?key={key}")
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

/// Persistent RFC 6455 WebSocket session speaking Gemini Live `BidiGenerateContent`.
pub struct GeminiLiveSession {
    stream: TcpStream,
    timeout: Duration,
    closed: bool,
}

impl GeminiLiveSession {
    /// Open a persistent Gemini Live session, send `setup` with `gui_action` tool declaration,
    /// and wait for `setupComplete`.
    pub fn connect(
        base_url: &str,
        api_key: &str,
        model: &str,
        system_prompt: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let ws_url = build_live_ws_url(base_url, api_key)?;
        let (host, port, path_and_query) = parse_ws_url(&ws_url)?;

        let addr = format!("{host}:{port}");
        let stream = TcpStream::connect(&addr)
            .map_err(|e| format!("Gemini Live WS connect to {addr} failed: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        let mut session = Self {
            stream,
            timeout,
            closed: false,
        };
        session.perform_handshake(&host, port, &path_and_query, api_key)?;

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
                        "description": "Execute a desktop GUI action on the user's screen or finish the task.",
                        "parameters": {
                            "type": "OBJECT",
                            "properties": {
                                "action": {
                                    "type": "STRING",
                                    "description": "One of: click, double_click, right_click, move, drag, type_text, key_press, scroll, wait, zoom, done, needs_confirmation"
                                },
                                "x": {
                                    "type": "INTEGER",
                                    "description": "X coordinate (physical pixel from the external coordinate ruler, or 0..1000 if coord_space='normalized_1000')"
                                },
                                "y": {
                                    "type": "INTEGER",
                                    "description": "Y coordinate (physical pixel from the external coordinate ruler, or 0..1000 if coord_space='normalized_1000')"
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
                                    "description": "Either 'physical_px' (default when reading the external ruler) or 'normalized_1000'"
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
        Ok(session)
    }

    /// Send the first screenshot + goal prompt and wait for the model's `gui_action` tool call.
    pub fn send_initial_frame(
        &mut self,
        image_b64: &str,
        mime_type: &str,
        prompt: &str,
    ) -> Result<LiveActionReply, String> {
        let started = Instant::now();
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
        self.wait_for_action_reply(started)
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
        // Deliver the updated screen frame first with turnComplete=false so the model
        // has the latest visual state immediately when toolResponse triggers its next turn.
        let frame_turn = json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [
                        { "inlineData": { "mimeType": mime_type, "data": image_b64 } },
                        { "text": next_prompt }
                    ]
                }],
                "turnComplete": false
            }
        });
        self.send_json(&frame_turn)?;

        if let Some(id) = call_id.filter(|s| !s.is_empty()) {
            let tool_resp = json!({
                "toolResponse": {
                    "functionResponses": [{
                        "id": id,
                        "name": "gui_action",
                        "response": { "result": result_summary }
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

        let host_header = if port == 80 {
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
        req.push_str("\r\n");

        self.stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("WS handshake write failed: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("WS handshake flush failed: {e}"))?;

        let header_bytes = read_http_headers(&mut self.stream)?;
        let header_str = String::from_utf8_lossy(&header_bytes);
        let mut lines = header_str.lines();
        let status_line = lines.next().unwrap_or("");
        if !status_line.contains(" 101 ") {
            return Err(format!("Gemini Live WS handshake rejected: {status_line}"));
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
                .map_err(|e| format!("invalid JSON from Gemini Live setup: {e} (raw: {text})"))?;
            if val.get("setupComplete").is_some() {
                return Ok(());
            }
            if let Some(err) = val.get("error") {
                return Err(format!("Gemini Live setup error: {err}"));
            }
        }
        Err("timed out waiting for Gemini Live setupComplete".to_string())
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
                return Err(format!("Gemini Live error: {err}"));
            }

            if let Some(calls) = val
                .get("toolCall")
                .and_then(|tc| tc.get("functionCalls"))
                .and_then(Value::as_array)
            {
                if let Some(first) = calls.first() {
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

        Err("timed out waiting for Gemini Live toolCall response".to_string())
    }

    fn send_json(&mut self, value: &Value) -> Result<(), String> {
        let payload =
            serde_json::to_vec(value).map_err(|e| format!("WS JSON serialize failed: {e}"))?;
        self.send_frame(0x1, &payload)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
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

        self.stream
            .write_all(&frame)
            .map_err(|e| format!("WS frame write failed: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("WS frame flush failed: {e}"))?;
        Ok(())
    }

    fn recv_message_text(&mut self) -> Result<String, String> {
        let mut assembled: Vec<u8> = Vec::new();
        let mut in_fragment = false;

        loop {
            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("WS frame header read failed: {e}"))?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7F) as u64;

            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("WS ext16 read failed: {e}"))?;
                len = u16::from_be_bytes(ext) as u64;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("WS ext64 read failed: {e}"))?;
                len = u64::from_be_bytes(ext);
            }

            if len > 16 * 1024 * 1024 {
                return Err(format!("WS frame exceeds 16 MiB safety cap ({len} bytes)"));
            }

            let mask_key = if masked {
                let mut k = [0u8; 4];
                self.stream
                    .read_exact(&mut k)
                    .map_err(|e| format!("WS mask read failed: {e}"))?;
                Some(k)
            } else {
                None
            };

            let mut payload = vec![0u8; len as usize];
            if !payload.is_empty() {
                self.stream
                    .read_exact(&mut payload)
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

fn parse_ws_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("expected ws:// URL, got {url}"))?;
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
        None => (authority.to_string(), 80),
    };
    if host.is_empty() {
        return Err(format!("empty host in {url}"));
    }
    Ok((host, port, path_and_query.to_string()))
}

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
        assert!(build_live_ws_url("https://example.com/v1", "sk").is_err());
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

            // 3. Expect follow-up frame + toolResponse -> reply with toolCall #2 (done)
            let (_op, f2) = read_masked_client_frame(&mut sock);
            let f2_val: Value = serde_json::from_slice(&f2).unwrap();
            assert_eq!(f2_val["clientContent"]["turnComplete"], false);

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
}
