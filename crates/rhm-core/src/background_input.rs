//! Background window capture (`PrintWindow`) and layered non-intrusive GUI execution
//! (UIA Control Patterns -> Chrome DevTools Protocol -> Win32 `PostMessageW` -> guarded `brief_focus`).

#[cfg(windows)]
use std::time::Instant;

/// Result of a per-window background capture.
#[derive(Debug, Clone)]
pub struct WindowCaptureResult {
    pub image: image::DynamicImage,
    pub hwnd: isize,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub backend: &'static str,
    pub elapsed_ms: u64,
}

/// Supported background input operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundOp {
    Click {
        x: i32,
        y: i32,
        button: String,
        count: u32,
    },
    TypeText {
        text: String,
    },
    KeyPress {
        keys: Vec<String>,
    },
    ActivateElement {
        name: String,
        control_type: Option<String>,
    },
    SetElementValue {
        name: String,
        control_type: Option<String>,
        text: String,
    },
}

/// Request to execute an action against a target window in the background.
#[derive(Debug, Clone)]
pub struct BackgroundActionRequest {
    pub window: String,
    pub op: BackgroundOp,
    pub allow_brief_focus: bool,
    pub cdp_port: Option<u16>,
}

/// Result of a background action execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BackgroundActionResult {
    pub ok: bool,
    pub execution_layer: &'static str,
    pub window_title: String,
    pub detail: String,
    pub elapsed_ms: u64,
}

/// Pack client `(x, y)` coordinates into a Win32 `LPARAM` (`(y << 16) | (x & 0xFFFF)`).
pub const fn pack_lparam(x: i32, y: i32) -> isize {
    let lo = (x as u32) & 0xFFFF;
    let hi = ((y as u32) & 0xFFFF) << 16;
    (hi | lo) as isize
}

/// Heuristic check for whether a window title/query suggests a Chromium/Electron target.
pub fn looks_like_cdp_target(window: &str) -> bool {
    let lower = window.to_ascii_lowercase();
    [
        "chrome",
        "edge",
        "msedge",
        "electron",
        "brave",
        "chromium",
        "vscode",
        "visual studio code",
        "discord",
        "slack",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Select the best matching CDP target JSON entry by title/URL hint.
pub fn select_cdp_target<'a>(
    targets: &'a [serde_json::Value],
    title_hint: &str,
) -> Option<&'a serde_json::Value> {
    if targets.is_empty() {
        return None;
    }
    let hint = title_hint.trim().to_ascii_lowercase();
    if !hint.is_empty() {
        if let Some(found) = targets.iter().find(|t| {
            let title = t
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let url = t
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            title.contains(&hint) || url.contains(&hint)
        }) {
            return Some(found);
        }
    }
    targets
        .iter()
        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .or_else(|| targets.first())
}

/// Guard check for `brief_focus`: returns `Err("USER_ACTIVE: ...")` if `last_input_age_ms < threshold_ms`.
pub fn check_user_idle_for_brief_focus(
    last_input_age_ms: u64,
    threshold_ms: u64,
) -> Result<(), String> {
    if last_input_age_ms < threshold_ms {
        Err(format!(
            "USER_ACTIVE: skipped brief_focus because user input is active ({last_input_age_ms}ms < {threshold_ms}ms)"
        ))
    } else {
        Ok(())
    }
}

/// Return whether a key name is a modifier (`ctrl`, `shift`, `alt`, `meta`/`win`/`super`).
pub fn is_modifier_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "shift" | "alt" | "meta" | "win" | "super"
    )
}

/// Expand a key combo into `(key, is_down)` events: modifiers pressed down first,
/// non-modifier keys pressed & released, then modifiers released in reverse order.
pub fn key_combo_events(keys: &[String]) -> Vec<(String, bool)> {
    let mut modifiers = Vec::new();
    let mut regular = Vec::new();
    for k in keys {
        if is_modifier_key(k) {
            modifiers.push(k.clone());
        } else {
            regular.push(k.clone());
        }
    }
    let mut events = Vec::with_capacity(keys.len() * 2);
    for m in &modifiers {
        events.push((m.clone(), true));
    }
    for k in &regular {
        events.push((k.clone(), true));
        events.push((k.clone(), false));
    }
    for m in modifiers.into_iter().rev() {
        events.push((m, false));
    }
    events
}

/// Lightweight Chrome DevTools Protocol (CDP) client over `127.0.0.1:<port>`.
pub mod cdp {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    use base64::Engine as _;

    use super::{key_combo_events, select_cdp_target};

    /// Probe whether a TCP port on `127.0.0.1` accepts connections within `timeout_ms`.
    pub fn is_port_open(port: u16, timeout_ms: u64) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
    }

    /// Fetch `/json` target list from `http://127.0.0.1:<port>/json`.
    pub fn list_targets(port: u16) -> Result<Vec<serde_json::Value>, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250))
            .map_err(|e| format!("CDP connect failed on port {port}: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));

        let req =
            format!("GET /json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("CDP HTTP write failed: {e}"))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| format!("CDP HTTP read failed: {e}"))?;
        let text = String::from_utf8_lossy(&raw);
        let body = text
            .split("\r\n\r\n")
            .nth(1)
            .ok_or_else(|| "CDP HTTP response missing body".to_string())?;

        serde_json::from_str::<Vec<serde_json::Value>>(body)
            .map_err(|e| format!("CDP target JSON parse failed: {e}"))
    }

    fn parse_ws_url(ws_url: &str) -> Result<(String, u16, String), String> {
        let without_scheme = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("Unsupported CDP WS scheme: {ws_url}"))?;
        let (host_port, path) = match without_scheme.find('/') {
            Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
            None => (without_scheme, "/"),
        };
        let (host, port_str) = host_port
            .rsplit_once(':')
            .ok_or_else(|| format!("Missing port in CDP WS URL: {ws_url}"))?;
        let port = port_str
            .parse::<u16>()
            .map_err(|e| format!("Invalid port in CDP WS URL: {e}"))?;
        Ok((host.to_string(), port, path.to_string()))
    }

    struct CdpSession {
        stream: TcpStream,
        next_id: u64,
    }

    impl CdpSession {
        fn connect(ws_url: &str) -> Result<Self, String> {
            let (host, port, path) = parse_ws_url(ws_url)?;
            let addr: SocketAddr = if host == "localhost" {
                SocketAddr::from(([127, 0, 0, 1], port))
            } else {
                let ip: std::net::IpAddr = host
                    .parse()
                    .map_err(|e| format!("Invalid CDP host IP {host}: {e}"))?;
                SocketAddr::from((ip, port))
            };

            let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
                .map_err(|e| format!("CDP WS connect failed: {e}"))?;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(3000)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(3000)));

            let key = "dGhlIHNhbXBsZSBub25jZQ==";
            let handshake = format!(
                "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            );
            stream
                .write_all(handshake.as_bytes())
                .map_err(|e| format!("CDP WS handshake write failed: {e}"))?;

            let mut hs_buf = [0u8; 2048];
            let n = stream
                .read(&mut hs_buf)
                .map_err(|e| format!("CDP WS handshake read failed: {e}"))?;
            let hs_resp = String::from_utf8_lossy(&hs_buf[..n]);
            if !hs_resp.contains("101") {
                return Err(format!(
                    "CDP WS handshake rejected: {}",
                    hs_resp.lines().next().unwrap_or("")
                ));
            }
            Ok(Self { stream, next_id: 1 })
        }

        fn send_command(
            &mut self,
            method: &str,
            params: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            let id = self.next_id;
            self.next_id += 1;

            let payload = serde_json::json!({
                "id": id,
                "method": method,
                "params": params,
            })
            .to_string();

            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let payload_bytes = payload.as_bytes();
            let mut frame = Vec::with_capacity(14 + payload_bytes.len());
            frame.push(0x81);
            if payload_bytes.len() < 126 {
                frame.push(0x80 | (payload_bytes.len() as u8));
            } else if payload_bytes.len() <= u16::MAX as usize {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(payload_bytes.len() as u16).to_be_bytes());
            } else {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(payload_bytes.len() as u64).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            for (i, b) in payload_bytes.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            self.stream
                .write_all(&frame)
                .map_err(|e| format!("CDP WS frame write failed: {e}"))?;

            loop {
                let mut hdr = [0u8; 2];
                self.stream
                    .read_exact(&mut hdr)
                    .map_err(|e| format!("CDP WS frame header read failed: {e}"))?;
                let masked = (hdr[1] & 0x80) != 0;
                let mut len = (hdr[1] & 0x7F) as u64;
                if len == 126 {
                    let mut ext = [0u8; 2];
                    self.stream
                        .read_exact(&mut ext)
                        .map_err(|e| e.to_string())?;
                    len = u16::from_be_bytes(ext) as u64;
                } else if len == 127 {
                    let mut ext = [0u8; 8];
                    self.stream
                        .read_exact(&mut ext)
                        .map_err(|e| e.to_string())?;
                    len = u64::from_be_bytes(ext);
                }
                let mut frame_mask = [0u8; 4];
                if masked {
                    self.stream
                        .read_exact(&mut frame_mask)
                        .map_err(|e| e.to_string())?;
                }
                let mut data = vec![0u8; len as usize];
                self.stream
                    .read_exact(&mut data)
                    .map_err(|e| e.to_string())?;
                if masked {
                    for (i, b) in data.iter_mut().enumerate() {
                        *b ^= frame_mask[i % 4];
                    }
                }
                let opcode = hdr[0] & 0x0F;
                if opcode == 0x8 {
                    return Err("CDP WS closed by peer".to_string());
                }
                if opcode != 0x1 {
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_slice(&data)
                    .map_err(|e| format!("CDP JSON parse error: {e}"))?;
                if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
                    if let Some(err) = msg.get("error") {
                        return Err(format!("CDP error for {method}: {err}"));
                    }
                    return Ok(msg
                        .get("result")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null));
                }
            }
        }
    }

    fn ws_url_for_target(port: u16, title_hint: &str) -> Result<String, String> {
        let targets = list_targets(port)?;
        let target = select_cdp_target(&targets, title_hint)
            .ok_or_else(|| format!("No CDP target found on port {port}"))?;
        target
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| "CDP target missing webSocketDebuggerUrl".to_string())
    }

    /// Capture a PNG screenshot via `Page.captureScreenshot`.
    pub fn cdp_capture_screenshot(
        port: u16,
        title_hint: &str,
    ) -> Result<image::DynamicImage, String> {
        let ws_url = ws_url_for_target(port, title_hint)?;
        let mut session = CdpSession::connect(&ws_url)?;
        let res = session.send_command(
            "Page.captureScreenshot",
            serde_json::json!({ "format": "png" }),
        )?;
        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "CDP Page.captureScreenshot missing base64 data".to_string())?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("CDP base64 decode failed: {e}"))?;
        image::load_from_memory(&bytes).map_err(|e| format!("CDP screenshot decode failed: {e}"))
    }

    /// Dispatch a mouse click via `Input.dispatchMouseEvent` over a single WebSocket connection.
    pub fn cdp_dispatch_click(
        port: u16,
        title_hint: &str,
        x: i32,
        y: i32,
        button: &str,
        click_count: u32,
    ) -> Result<(), String> {
        let ws_url = ws_url_for_target(port, title_hint)?;
        let mut session = CdpSession::connect(&ws_url)?;
        let btn = match button.to_ascii_lowercase().as_str() {
            "right" => "right",
            "middle" => "middle",
            _ => "left",
        };
        let count = click_count.max(1);
        let _ = session.send_command(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
                "button": "none",
                "clickCount": 0
            }),
        )?;
        let _ = session.send_command(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": btn,
                "clickCount": count
            }),
        )?;
        let _ = session.send_command(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": btn,
                "clickCount": count
            }),
        )?;
        Ok(())
    }

    /// Insert text via `Input.insertText`.
    pub fn cdp_insert_text(port: u16, title_hint: &str, text: &str) -> Result<(), String> {
        let ws_url = ws_url_for_target(port, title_hint)?;
        let mut session = CdpSession::connect(&ws_url)?;
        let _ = session.send_command("Input.insertText", serde_json::json!({ "text": text }))?;
        Ok(())
    }

    /// Dispatch a single key press via `Input.dispatchKeyEvent` over one WebSocket connection.
    pub fn cdp_dispatch_key(port: u16, title_hint: &str, key: &str) -> Result<(), String> {
        cdp_dispatch_keys(port, title_hint, &[key.to_string()])
    }

    /// Dispatch a key or key combo (modifiers held across the combo) over one WebSocket connection.
    pub fn cdp_dispatch_keys(port: u16, title_hint: &str, keys: &[String]) -> Result<(), String> {
        let ws_url = ws_url_for_target(port, title_hint)?;
        let mut session = CdpSession::connect(&ws_url)?;
        for (key, is_down) in key_combo_events(keys) {
            let ev_type = if is_down { "keyDown" } else { "keyUp" };
            let _ = session.send_command(
                "Input.dispatchKeyEvent",
                serde_json::json!({ "type": ev_type, "key": key }),
            )?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    use super::*;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, ScreenToClient, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, SRCCOPY,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, VK_BACK,
        VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_MENU, VK_NEXT,
        VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowRect,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
        SetCursorPos, SetForegroundWindow, SM_CXSCREEN, SM_CYSCREEN, WM_CHAR, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };

    const PW_RENDERFULLCONTENT_FLAG: u32 = 0x0000_0002;
    const MK_LBUTTON_FLAG: usize = 0x0001;
    const MK_RBUTTON_FLAG: usize = 0x0002;

    #[repr(C)]
    struct RawLastInputInfo {
        cb_size: u32,
        dw_time: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn PrintWindow(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;
        fn GetLastInputInfo(plii: *mut RawLastInputInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn QueryFullProcessImageNameW(
            h_process: *mut c_void,
            dw_flags: u32,
            lp_exe_name: *mut u16,
            lpdw_size: *mut u32,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    fn window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if len <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    fn window_process_stem(hwnd: HWND) -> Option<String> {
        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 {
            return None;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0;
            let _ = CloseHandle(handle);
            if !ok || len == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            let fname = full.rsplit(['\\', '/']).next().unwrap_or(&full);
            let stem = fname
                .strip_suffix(".exe")
                .or_else(|| fname.strip_suffix(".EXE"))
                .unwrap_or(fname);
            Some(stem.to_lowercase())
        }
    }

    struct EnumCtx {
        needle: String,
        needle_stem: String,
        title_matched: Option<HWND>,
        proc_matched: Option<HWND>,
    }

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        if IsWindowVisible(hwnd).as_bool() {
            let title = window_title(hwnd);
            if !title.is_empty() {
                if title.to_lowercase().contains(&ctx.needle) {
                    ctx.title_matched = Some(hwnd);
                    return BOOL(0);
                }
                if ctx.proc_matched.is_none() && !ctx.needle_stem.is_empty() {
                    if let Some(stem) = window_process_stem(hwnd) {
                        if stem == ctx.needle_stem || stem.contains(&ctx.needle_stem) {
                            ctx.proc_matched = Some(hwnd);
                        }
                    }
                }
            }
        }
        BOOL(1)
    }

    struct PidEnumCtx {
        target_pid: u32,
        matched: Option<HWND>,
    }

    unsafe extern "system" fn enum_windows_by_pid_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut PidEnumCtx);
        if IsWindowVisible(hwnd).as_bool() {
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == ctx.target_pid {
                ctx.matched = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    pub fn resolve_window_by_pid(pid: u32) -> Result<(HWND, String), String> {
        let mut ctx = PidEnumCtx {
            target_pid: pid,
            matched: None,
        };
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_by_pid_proc),
                LPARAM(&mut ctx as *mut PidEnumCtx as isize),
            );
        }
        match ctx.matched {
            Some(hwnd) => {
                let title = window_title(hwnd);
                Ok((hwnd, title))
            }
            None => Err(format!("No visible window matched pid {pid}")),
        }
    }

    fn parse_pid_query(query: &str) -> Option<u32> {
        let trimmed = query.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("pid:") {
            return rest.trim().parse::<u32>().ok();
        }
        None
    }

    pub fn resolve_window_with_pid(
        query: &str,
        pid: Option<u32>,
    ) -> Result<(HWND, String), String> {
        if let Some(target_pid) = pid {
            return resolve_window_by_pid(target_pid);
        }
        if let Some(parsed_pid) = parse_pid_query(query) {
            return resolve_window_by_pid(parsed_pid);
        }
        resolve_window(query)
    }

    fn resolve_window(query: &str) -> Result<(HWND, String), String> {
        if let Some(parsed_pid) = parse_pid_query(query) {
            return resolve_window_by_pid(parsed_pid);
        }
        if let Ok(raw) = query.trim().parse::<isize>() {
            let hwnd = HWND(raw as *mut c_void);
            if !hwnd.is_invalid() {
                let title = window_title(hwnd);
                return Ok((hwnd, title));
            }
        }
        let needle = query.trim().to_lowercase();
        let needle_stem = needle.strip_suffix(".exe").unwrap_or(&needle).to_string();
        let mut ctx = EnumCtx {
            needle,
            needle_stem,
            title_matched: None,
            proc_matched: None,
        };
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_proc),
                LPARAM(&mut ctx as *mut EnumCtx as isize),
            );
        }
        match ctx.title_matched.or(ctx.proc_matched) {
            Some(hwnd) => {
                let title = window_title(hwnd);
                Ok((hwnd, title))
            }
            None => Err(format!("No visible window matched '{query}'")),
        }
    }

    pub fn capture_window_image(query: &str) -> Result<WindowCaptureResult, String> {
        capture_window_image_with_pid(query, None)
    }

    pub fn capture_window_image_with_pid(
        query: &str,
        pid: Option<u32>,
    ) -> Result<WindowCaptureResult, String> {
        let _dpi = crate::gui_safety::DpiAwarenessGuard::enter();
        let start = Instant::now();
        let (hwnd, title) = resolve_window_with_pid(query, pid)?;

        if unsafe { IsIconic(hwnd) }.as_bool() {
            return Err(
                "WINDOW_MINIMIZED: target window is minimized and cannot be captured in background"
                    .to_string(),
            );
        }

        let mut rect = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut rect).map_err(|e| format!("GetWindowRect failed: {e}"))?;
        }
        let width = (rect.right - rect.left).max(1) as u32;
        let height = (rect.bottom - rect.top).max(1) as u32;

        unsafe {
            let hdc_screen = GetDC(HWND::default());
            if hdc_screen.is_invalid() {
                return Err("GetDC(0) failed".to_string());
            }
            let mem_dc = CreateCompatibleDC(hdc_screen);
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(HWND::default(), hdc_screen);
                return Err("CreateCompatibleDC failed".to_string());
            }
            let bitmap = CreateCompatibleBitmap(hdc_screen, width as i32, height as i32);
            if bitmap.is_invalid() {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), hdc_screen);
                return Err("CreateCompatibleBitmap failed".to_string());
            }
            let old_obj = SelectObject(mem_dc, bitmap);

            let mut backend = "print_window_full";
            let ok = PrintWindow(hwnd.0, mem_dc.0, PW_RENDERFULLCONTENT_FLAG) != 0;
            if !ok {
                backend = "print_window_basic";
                let ok_fallback = PrintWindow(hwnd.0, mem_dc.0, 0) != 0;
                if !ok_fallback {
                    backend = "bitblt_fallback";
                    let _ = BitBlt(
                        mem_dc,
                        0,
                        0,
                        width as i32,
                        height as i32,
                        hdc_screen,
                        rect.left,
                        rect.top,
                        SRCCOPY,
                    );
                }
            }

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = width as i32;
            bmi.bmiHeader.biHeight = -(height as i32);
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;

            let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
            let rows = GetDIBits(
                mem_dc,
                bitmap,
                0,
                height,
                Some(bgra.as_mut_ptr().cast::<c_void>()),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            if !old_obj.is_invalid() {
                let _ = SelectObject(mem_dc, old_obj);
            }
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), hdc_screen);

            if rows == 0 {
                return Err("GetDIBits returned 0 scanlines".to_string());
            }

            for px in bgra.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                px[3] = 255;
            }
            let img_buf = image::RgbaImage::from_raw(width, height, bgra)
                .ok_or_else(|| "Failed to construct RgbaImage from window bitmap".to_string())?;

            Ok(WindowCaptureResult {
                image: image::DynamicImage::ImageRgba8(img_buf),
                hwnd: hwnd.0 as isize,
                title,
                width,
                height,
                backend,
                elapsed_ms: start.elapsed().as_millis() as u64,
            })
        }
    }

    fn key_to_vk(key: &str) -> u16 {
        match key.to_ascii_lowercase().as_str() {
            "enter" | "return" => VK_RETURN.0,
            "tab" => VK_TAB.0,
            "esc" | "escape" => VK_ESCAPE.0,
            "space" => VK_SPACE.0,
            "backspace" => VK_BACK.0,
            "delete" | "del" => VK_DELETE.0,
            "up" => VK_UP.0,
            "down" => VK_DOWN.0,
            "left" => VK_LEFT.0,
            "right" => VK_RIGHT.0,
            "home" => VK_HOME.0,
            "end" => VK_END.0,
            "pageup" | "pgup" => VK_PRIOR.0,
            "pagedown" | "pgdn" => VK_NEXT.0,
            "ctrl" | "control" => VK_CONTROL.0,
            "shift" => VK_SHIFT.0,
            "alt" => VK_MENU.0,
            other => other
                .as_bytes()
                .first()
                .copied()
                .unwrap_or(0)
                .to_ascii_uppercase() as u16,
        }
    }

    fn post_win32_op(hwnd: HWND, op: &BackgroundOp) -> Result<String, String> {
        unsafe {
            match op {
                BackgroundOp::Click {
                    x,
                    y,
                    button,
                    count,
                } => {
                    let mut pt = POINT { x: *x, y: *y };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let lparam = LPARAM(pack_lparam(pt.x, pt.y));
                    let (down_msg, up_msg, down_wparam) = if button.eq_ignore_ascii_case("right") {
                        (WM_RBUTTONDOWN, WM_RBUTTONUP, WPARAM(MK_RBUTTON_FLAG))
                    } else {
                        (WM_LBUTTONDOWN, WM_LBUTTONUP, WPARAM(MK_LBUTTON_FLAG))
                    };
                    let clicks = (*count).max(1);
                    for _ in 0..clicks {
                        let _ = PostMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), lparam);
                        let _ = PostMessageW(hwnd, down_msg, down_wparam, lparam);
                        let _ = PostMessageW(hwnd, up_msg, WPARAM(0), lparam);
                    }
                    Ok(format!(
                        "PostMessageW click client=({}, {}) {button} x{clicks}",
                        pt.x, pt.y
                    ))
                }
                BackgroundOp::TypeText { text } => {
                    for unit in text.encode_utf16() {
                        let _ = PostMessageW(hwnd, WM_CHAR, WPARAM(unit as usize), LPARAM(0));
                    }
                    Ok(format!(
                        "PostMessageW WM_CHAR {} code units",
                        text.encode_utf16().count()
                    ))
                }
                BackgroundOp::KeyPress { keys } => {
                    for (key, is_down) in key_combo_events(keys) {
                        let vk = key_to_vk(&key) as usize;
                        let msg = if is_down { WM_KEYDOWN } else { WM_KEYUP };
                        let _ = PostMessageW(hwnd, msg, WPARAM(vk), LPARAM(0));
                    }
                    Ok(format!("PostMessageW keys {keys:?}"))
                }
                BackgroundOp::ActivateElement { name, .. } => Err(format!(
                    "PostMessageW does not support ActivateElement for '{name}'"
                )),
                BackgroundOp::SetElementValue { name, .. } => Err(format!(
                    "PostMessageW does not support SetElementValue for '{name}'"
                )),
            }
        }
    }

    fn send_foreground_input_op(hwnd: HWND, op: &BackgroundOp) -> Result<String, String> {
        unsafe {
            match op {
                BackgroundOp::Click {
                    x,
                    y,
                    button,
                    count,
                } => {
                    let mut rect = RECT::default();
                    if GetWindowRect(hwnd, &mut rect).is_ok() {
                        let screen_x = rect.left + *x;
                        let screen_y = rect.top + *y;
                        let _ = SetCursorPos(screen_x, screen_y);
                        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(1) as f64;
                        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(1) as f64;
                        let abs_x = ((screen_x as f64 / screen_w) * 65535.0) as i32;
                        let abs_y = ((screen_y as f64 / screen_h) * 65535.0) as i32;
                        let (down_flag, up_flag) = if button.eq_ignore_ascii_case("right") {
                            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
                        } else {
                            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
                        };
                        let clicks = (*count).max(1);
                        let mut inputs = Vec::with_capacity((clicks as usize) * 2);
                        for _ in 0..clicks {
                            inputs.push(INPUT {
                                r#type: INPUT_MOUSE,
                                Anonymous: INPUT_0 {
                                    mi: MOUSEINPUT {
                                        dx: abs_x,
                                        dy: abs_y,
                                        mouseData: 0,
                                        dwFlags: MOUSEEVENTF_MOVE
                                            | MOUSEEVENTF_ABSOLUTE
                                            | down_flag,
                                        time: 0,
                                        dwExtraInfo: 0,
                                    },
                                },
                            });
                            inputs.push(INPUT {
                                r#type: INPUT_MOUSE,
                                Anonymous: INPUT_0 {
                                    mi: MOUSEINPUT {
                                        dx: abs_x,
                                        dy: abs_y,
                                        mouseData: 0,
                                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | up_flag,
                                        time: 0,
                                        dwExtraInfo: 0,
                                    },
                                },
                            });
                        }
                        let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        if sent == 0 {
                            return Err("SendInput mouse click failed".to_string());
                        }
                    }
                    Ok(format!("SendInput click ({x}, {y}) {button} x{count}"))
                }
                BackgroundOp::TypeText { text } => {
                    let mut inputs = Vec::new();
                    for unit in text.encode_utf16() {
                        inputs.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: Default::default(),
                                    wScan: unit,
                                    dwFlags: KEYEVENTF_UNICODE,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                        inputs.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: Default::default(),
                                    wScan: unit,
                                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                    if !inputs.is_empty() {
                        let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        if sent == 0 {
                            return Err("SendInput TypeText failed".to_string());
                        }
                    }
                    Ok(format!(
                        "SendInput unicode {} code units",
                        text.encode_utf16().count()
                    ))
                }
                BackgroundOp::KeyPress { keys } => {
                    let events = key_combo_events(keys);
                    let mut inputs = Vec::with_capacity(events.len());
                    for (key, is_down) in events {
                        let vk = key_to_vk(&key);
                        inputs.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(
                                        vk,
                                    ),
                                    wScan: 0,
                                    dwFlags: if is_down {
                                        Default::default()
                                    } else {
                                        KEYEVENTF_KEYUP
                                    },
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                    if !inputs.is_empty() {
                        let sent = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                        if sent == 0 {
                            return Err("SendInput KeyPress failed".to_string());
                        }
                    }
                    Ok(format!("SendInput keys {keys:?}"))
                }
                BackgroundOp::ActivateElement { name, .. } => Err(format!(
                    "SendInput does not support ActivateElement for '{name}'"
                )),
                BackgroundOp::SetElementValue { name, .. } => Err(format!(
                    "SendInput does not support SetElementValue for '{name}'"
                )),
            }
        }
    }

    fn last_input_age_ms() -> u64 {
        let mut lii = RawLastInputInfo {
            cb_size: std::mem::size_of::<RawLastInputInfo>() as u32,
            dw_time: 0,
        };
        unsafe {
            if GetLastInputInfo(&mut lii) != 0 {
                let now = GetTickCount();
                now.wrapping_sub(lii.dw_time) as u64
            } else {
                u64::MAX
            }
        }
    }

    pub fn execute_background_action(
        req: BackgroundActionRequest,
    ) -> Result<BackgroundActionResult, String> {
        let start = Instant::now();
        let (hwnd, title) = resolve_window(&req.window)?;

        // Layer 1: UIA Control Patterns (zero focus steal, zero cursor move).
        match &req.op {
            BackgroundOp::ActivateElement { name, control_type } => {
                let pat_req = crate::desktop_input::UiaPatternRequest {
                    window: Some(title.as_str()),
                    name: Some(name.as_str()),
                    control_type: control_type.as_deref(),
                    x: None,
                    y: None,
                    op: crate::desktop_input::UiaPatternOp::AutoClick,
                };
                if let Ok(Some(pat)) = crate::desktop_input::try_uia_pattern_action(&pat_req) {
                    return Ok(BackgroundActionResult {
                        ok: true,
                        execution_layer: "uia_pattern",
                        window_title: title,
                        detail: format!("{} on '{}'", pat.pattern, pat.element_name),
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
            BackgroundOp::SetElementValue {
                name,
                control_type,
                text,
            } => {
                let pat_req = crate::desktop_input::UiaPatternRequest {
                    window: Some(title.as_str()),
                    name: Some(name.as_str()),
                    control_type: control_type.as_deref(),
                    x: None,
                    y: None,
                    op: crate::desktop_input::UiaPatternOp::SetValue(text.clone()),
                };
                if let Ok(Some(pat)) = crate::desktop_input::try_uia_pattern_action(&pat_req) {
                    return Ok(BackgroundActionResult {
                        ok: true,
                        execution_layer: "uia_pattern",
                        window_title: title,
                        detail: format!("{} on '{}'", pat.pattern, pat.element_name),
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
            BackgroundOp::Click { x, y, .. } => {
                let mut rect = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
                    let pat_req = crate::desktop_input::UiaPatternRequest {
                        window: Some(title.as_str()),
                        name: None,
                        control_type: None,
                        x: Some(rect.left + *x),
                        y: Some(rect.top + *y),
                        op: crate::desktop_input::UiaPatternOp::AutoClick,
                    };
                    if let Ok(Some(pat)) = crate::desktop_input::try_uia_pattern_action(&pat_req) {
                        return Ok(BackgroundActionResult {
                            ok: true,
                            execution_layer: "uia_pattern",
                            window_title: title,
                            detail: format!(
                                "{} at ({x}, {y}) ('{}')",
                                pat.pattern, pat.element_name
                            ),
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                    }
                }
            }
            _ => {}
        }

        // Layer 2: CDP (explicit port or auto-probe 9222 for Chromium/Electron).
        let cdp_port = req.cdp_port.or_else(|| {
            if (looks_like_cdp_target(&req.window) || looks_like_cdp_target(&title))
                && cdp::is_port_open(9222, 80)
            {
                Some(9222)
            } else {
                None
            }
        });
        if let Some(port) = cdp_port {
            let cdp_res = match &req.op {
                BackgroundOp::Click {
                    x,
                    y,
                    button,
                    count,
                } => cdp::cdp_dispatch_click(port, &title, *x, *y, button, *count),
                BackgroundOp::TypeText { text } => cdp::cdp_insert_text(port, &title, text),
                BackgroundOp::KeyPress { keys } => cdp::cdp_dispatch_keys(port, &title, keys),
                _ => Err("CDP does not handle named UIA elements directly".to_string()),
            };
            if cdp_res.is_ok() {
                return Ok(BackgroundActionResult {
                    ok: true,
                    execution_layer: "cdp",
                    window_title: title,
                    detail: format!("CDP port {port}"),
                    elapsed_ms: start.elapsed().as_millis() as u64,
                });
            }
        }

        // Layer 3: Win32 PostMessageW.
        if let Ok(detail) = post_win32_op(hwnd, &req.op) {
            return Ok(BackgroundActionResult {
                ok: true,
                execution_layer: "win32_msg",
                window_title: title,
                detail,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }

        // Layer 4: Guarded brief_focus (only when explicitly enabled & user is idle).
        if !req.allow_brief_focus {
            return Err(
                "Background execution layers exhausted and allow_brief_focus is false".to_string(),
            );
        }
        check_user_idle_for_brief_focus(last_input_age_ms(), 350)?;

        unsafe {
            let prev_fg = GetForegroundWindow();
            let mut prev_cursor = POINT::default();
            let _ = GetCursorPos(&mut prev_cursor);

            let _ = SetForegroundWindow(hwnd);
            let detail = send_foreground_input_op(hwnd, &req.op)?;

            let _ = SetCursorPos(prev_cursor.x, prev_cursor.y);
            if !prev_fg.is_invalid() {
                let _ = SetForegroundWindow(prev_fg);
            }

            Ok(BackgroundActionResult {
                ok: true,
                execution_layer: "brief_focus",
                window_title: title,
                detail,
                elapsed_ms: start.elapsed().as_millis() as u64,
            })
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn capture_window_image(_query: &str) -> Result<WindowCaptureResult, String> {
        Err("background window capture is currently supported on Windows".to_string())
    }

    pub fn capture_window_image_with_pid(
        _query: &str,
        _pid: Option<u32>,
    ) -> Result<WindowCaptureResult, String> {
        Err("background window capture is currently supported on Windows".to_string())
    }

    pub fn execute_background_action(
        _req: BackgroundActionRequest,
    ) -> Result<BackgroundActionResult, String> {
        Err("background window actions are currently supported on Windows".to_string())
    }
}

pub use imp::{capture_window_image, capture_window_image_with_pid, execute_background_action};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_lparam() {
        assert_eq!(pack_lparam(0, 0), 0);
        assert_eq!(pack_lparam(10, 20), (20isize << 16) | 10isize);
        let packed = pack_lparam(-1, 5) as u32;
        assert_eq!(packed & 0xFFFF, 0xFFFF);
        assert_eq!(packed >> 16, 5);
    }

    #[test]
    fn test_select_cdp_target_matching() {
        let targets = vec![
            serde_json::json!({ "type": "page", "title": "Settings", "url": "chrome://settings" }),
            serde_json::json!({ "type": "page", "title": "GitHub PR #42", "url": "https://github.com" }),
        ];
        let picked = select_cdp_target(&targets, "github").expect("should match github");
        assert_eq!(picked["title"], "GitHub PR #42");

        let fallback = select_cdp_target(&targets, "nonexistent").expect("should fallback to page");
        assert_eq!(fallback["type"], "page");
    }

    #[test]
    fn test_cdp_target_heuristic() {
        assert!(looks_like_cdp_target("Google Chrome"));
        assert!(looks_like_cdp_target("Visual Studio Code"));
        assert!(!looks_like_cdp_target("Notepad"));
    }

    #[test]
    fn test_user_active_guard() {
        assert!(check_user_idle_for_brief_focus(100, 350).is_err());
        assert!(check_user_idle_for_brief_focus(350, 350).is_ok());
        assert!(check_user_idle_for_brief_focus(1200, 350).is_ok());
    }
}
