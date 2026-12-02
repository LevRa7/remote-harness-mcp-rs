//! Interactive console TUI (`rhm`) matching Python `core/menu.py`.
//!
//! Connects as a pure external HTTP client to an already-running `rhm-desktop`
//! or `rhm-node` service (`GET /health` + `POST /local/control`) and never
//! attempts to bind the server port.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use qrcode::{Color, EcLevel, QrCode};
use reqwest::Client;
use serde_json::{json, Value};

use crate::cli_control::{call_node_control, ControlTarget};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const EVENT_POLL_STEP: Duration = Duration::from_millis(80);
const QR_MIN_COLS: u16 = 88;

const ANSI_RESET: &str = "\x1b[0m";
const ANSI_BOLD: &str = "\x1b[1m";
const ANSI_DIM: &str = "\x1b[2m";
const ANSI_GREEN: &str = "\x1b[32m";
const ANSI_YELLOW: &str = "\x1b[33m";
const ANSI_RED: &str = "\x1b[31m";
const ANSI_CYAN: &str = "\x1b[36m";
const ANSI_BADGE: &str = "\x1b[1;36m";

/// Display language for the interactive TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLang {
    En,
    Ru,
}

impl UiLang {
    /// Parse a language code (`"ru"`, `"ru-RU"`, `"en"`, etc.).
    pub fn from_code(raw: &str) -> Self {
        if raw.trim().to_ascii_lowercase().starts_with("ru") {
            Self::Ru
        } else {
            Self::En
        }
    }

    /// Detect initial UI language from `RHM_LANG` or system locale env vars.
    pub fn detect_initial() -> Self {
        for key in ["RHM_LANG", "LC_ALL", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Self::from_code(trimmed);
                }
            }
        }
        Self::En
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::En => Self::Ru,
            Self::Ru => Self::En,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::En => "EN",
            Self::Ru => "RU",
        }
    }
}

/// Snapshot of live node state fetched from `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSnapshot {
    pub online: bool,
    pub node_name: String,
    pub version: Option<String>,
    pub read_only: bool,
    pub paused: bool,
    pub remote_control: bool,
    pub sandbox_enabled: bool,
    pub sandbox_network: bool,
    pub workspace: String,
    pub usage_today: u64,
    pub active_sse_sessions: u64,
    pub public_url: Option<String>,
    pub language: Option<String>,
    pub orchestrator_enabled: bool,
    pub orchestrator_harnesses: u64,
    pub orchestrator_endpoints: u64,
    pub orchestrator_models: u64,
    pub orchestrator_running: u64,
    pub error: Option<String>,
}

impl NodeSnapshot {
    pub fn offline(error: Option<String>) -> Self {
        Self {
            online: false,
            node_name: "—".to_string(),
            version: None,
            read_only: false,
            paused: false,
            remote_control: true,
            sandbox_enabled: false,
            sandbox_network: false,
            workspace: String::new(),
            usage_today: 0,
            active_sse_sessions: 0,
            public_url: None,
            language: None,
            orchestrator_enabled: false,
            orchestrator_harnesses: 0,
            orchestrator_endpoints: 0,
            orchestrator_models: 0,
            orchestrator_running: 0,
            error,
        }
    }

    pub fn from_health_json(payload: &Value) -> Self {
        let node_name = payload
            .get("server_name")
            .or_else(|| payload.get("server"))
            .or_else(|| payload.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("rhm-node")
            .to_string();
        let version = payload
            .get("version")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let read_only = payload
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let paused = payload
            .get("paused")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let remote_control = payload
            .get("remote_control")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sandbox_enabled = payload
            .get("sandbox_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sandbox_network = payload
            .get("sandbox_network")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let workspace = payload
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let usage_today = payload
            .get("usage_today")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let active_sse_sessions = payload
            .get("active_sse_sessions")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let public_url = payload
            .get("public_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let language = payload
            .get("language")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let orchestrator_enabled = payload
            .get("orchestrator_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let orchestrator_harnesses = payload
            .get("orchestrator_harnesses")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let orchestrator_endpoints = payload
            .get("orchestrator_endpoints")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let orchestrator_models = payload
            .get("orchestrator_models")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let orchestrator_running = payload
            .get("orchestrator_running")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        Self {
            online: true,
            node_name,
            version,
            read_only,
            paused,
            remote_control,
            sandbox_enabled,
            sandbox_network,
            workspace,
            usage_today,
            active_sse_sessions,
            public_url,
            language,
            orchestrator_enabled,
            orchestrator_harnesses,
            orchestrator_endpoints,
            orchestrator_models,
            orchestrator_running,
            error: None,
        }
    }
}

/// Complete client-side TUI view state.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub snapshot: NodeSnapshot,
    pub lang: UiLang,
    pub lang_overridden: bool,
    pub show_help: bool,
    pub editing_home: bool,
    pub home_input: String,
    pub notice: Option<String>,
    pub target: ControlTarget,
}

impl TuiState {
    pub fn new(target: ControlTarget) -> Self {
        Self {
            snapshot: NodeSnapshot::offline(None),
            lang: UiLang::detect_initial(),
            lang_overridden: false,
            show_help: false,
            editing_home: false,
            home_input: String::new(),
            notice: None,
            target,
        }
    }

    /// Active MCP endpoint URL (prefers active public tunnel over localhost).
    pub fn active_mcp_url(&self) -> String {
        if let Some(ref public_url) = self.snapshot.public_url {
            let trimmed = public_url.trim_end_matches('/');
            if trimmed.ends_with("/mcp") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/mcp")
            }
        } else {
            self.target.mcp_url()
        }
    }

    /// Endpoint encoded into the QR code (includes `?token=...` when auth is enabled).
    pub fn qr_payload(&self) -> String {
        let mcp_url = self.active_mcp_url();
        if !self.target.no_auth {
            if let Some(ref token) = self.target.token {
                let trimmed = token.trim();
                if !trimmed.is_empty() {
                    return format!("{mcp_url}?token={trimmed}");
                }
            }
        }
        mcp_url
    }

    fn apply_snapshot(&mut self, snapshot: NodeSnapshot) {
        if !self.lang_overridden {
            if let Some(ref server_lang) = snapshot.language {
                self.lang = UiLang::from_code(server_lang);
            }
        }
        self.snapshot = snapshot;
    }
}

/// Map Cyrillic (Russian ЙЦУКЕН) hotkey characters onto their QWERTY Latin
/// equivalents so hotkeys work regardless of the active keyboard layout.
pub fn normalize_hotkey(c: char) -> char {
    match c {
        'й' => 'q',
        'Й' => 'Q',
        'в' => 'd',
        'В' => 'D',
        'ш' => 'i',
        'Ш' => 'I',
        'с' => 'c',
        'С' => 'C',
        'з' => 'p',
        'З' => 'P',
        'к' => 'r',
        'К' => 'R',
        'д' => 'l',
        'Д' => 'L',
        'щ' => 'o',
        'Щ' => 'O',
        other => other,
    }
}

/// Render a QR code as crisp Unicode half-block lines (`▀`, `▄`, `█`, ` `) with
/// an inverted 1-module quiet zone suitable for dark terminals.
pub fn render_qr_half_blocks(data: &str) -> Option<Vec<String>> {
    if data.is_empty() {
        return None;
    }
    let code = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::L)
        .or_else(|_| QrCode::new(data.as_bytes()))
        .ok()?;
    let qr_width = code.width();
    let total = qr_width + 2; // 1-module quiet zone on each side

    let is_light = |x: usize, y: usize| -> bool {
        if x == 0 || y == 0 || x == total - 1 || y == total - 1 {
            return true;
        }
        matches!(code[(x - 1, y - 1)], Color::Light)
    };

    let mut lines = Vec::with_capacity(total.div_ceil(2));
    let mut y = 0;
    while y < total {
        let mut row = String::with_capacity(total * 3);
        for x in 0..total {
            let top = is_light(x, y);
            let bot = if y + 1 < total {
                is_light(x, y + 1)
            } else {
                false
            };
            let ch = match (top, bot) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            row.push(ch);
        }
        lines.push(row);
        y += 2;
    }
    Some(lines)
}

struct StyledLine {
    plain_len: usize,
    rendered: String,
}

impl StyledLine {
    fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        let plain_len = text.chars().count();
        Self {
            plain_len,
            rendered: text,
        }
    }

    fn styled(plain_len: usize, rendered: String) -> Self {
        Self {
            plain_len,
            rendered,
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars == 0 {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn build_left_column(state: &TuiState, max_width: usize) -> Vec<StyledLine> {
    let snap = &state.snapshot;
    let ru = state.lang == UiLang::Ru;
    let mut lines = Vec::new();

    // Status + Node + Usage
    let (status_color, status_text) = if !snap.online {
        (ANSI_RED, "○ OFFLINE")
    } else if snap.paused {
        (ANSI_YELLOW, "● PAUSED")
    } else {
        (ANSI_GREEN, "● ONLINE")
    };

    let status_lbl = if ru { "Статус:" } else { "Status:" };
    let node_lbl = if ru { "Узел:" } else { "Node:" };
    let calls_word = if ru { "выз." } else { "calls" };
    let usage_lbl = if ru {
        "Сегодня:"
    } else {
        "Usage today:"
    };

    let line1_plain = format!("{status_lbl} {status_text}   {node_lbl} {}", snap.node_name);
    let line1_rendered = format!(
        "{ANSI_DIM}{status_lbl}{ANSI_RESET} {status_color}{ANSI_BOLD}{status_text}{ANSI_RESET}   {ANSI_DIM}{node_lbl}{ANSI_RESET} {ANSI_BOLD}{}{ANSI_RESET}",
        snap.node_name
    );
    lines.push(StyledLine::styled(
        line1_plain.chars().count(),
        line1_rendered,
    ));

    let line2_plain = format!("{usage_lbl} {} {calls_word}", snap.usage_today);
    let line2_rendered = format!(
        "{ANSI_DIM}{usage_lbl}{ANSI_RESET} {ANSI_BOLD}{}{ANSI_RESET} {calls_word}",
        snap.usage_today
    );
    lines.push(StyledLine::styled(
        line2_plain.chars().count(),
        line2_rendered,
    ));

    lines.push(StyledLine::plain(""));

    // Funnel / Tunnel / Localhost
    if let Some(ref pub_url) = snap.public_url {
        let is_funnel = pub_url.contains(".ts.net");
        let label = if is_funnel {
            "Funnel:"
        } else if ru {
            "Туннель:"
        } else {
            "Tunnel:"
        };
        let on_tag = if ru { "(вкл)" } else { "(on)" };
        let avail = max_width.saturating_sub(label.chars().count() + on_tag.chars().count() + 2);
        let display_url = truncate_chars(pub_url, avail.max(16));
        let plain = format!("{label} {display_url} {on_tag}");
        let rendered = format!(
            "{ANSI_DIM}{label}{ANSI_RESET} {ANSI_CYAN}{display_url}{ANSI_RESET} {ANSI_GREEN}{on_tag}{ANSI_RESET}"
        );
        lines.push(StyledLine::styled(plain.chars().count(), rendered));
    } else {
        let label = if ru { "Туннель:" } else { "Tunnel:" };
        let local = format!(
            "Localhost ({}:{})",
            state.target.probe_host(),
            state.target.port
        );
        let plain = format!("{label} {local}");
        let rendered = format!("{ANSI_DIM}{label}{ANSI_RESET} {local}");
        lines.push(StyledLine::styled(plain.chars().count(), rendered));
    }

    // Mode
    let mode_lbl = if ru { "Режим:" } else { "Mode:" };
    let ro_txt = if ru {
        "Только чтение"
    } else {
        "Read-only"
    };
    let full_txt = if ru {
        "Полный доступ"
    } else {
        "Full access"
    };
    let mode_hint = "(Tab / Left / Right)";
    let (mode_plain, mode_rendered) = if snap.read_only {
        let plain = format!("{mode_lbl} <  [ {ro_txt} ]    {full_txt}  >  {mode_hint}");
        let rendered = format!(
            "{ANSI_DIM}{mode_lbl}{ANSI_RESET} <  {ANSI_YELLOW}{ANSI_BOLD}[ {ro_txt} ]{ANSI_RESET}    {ANSI_DIM}{full_txt}{ANSI_RESET}  >  {ANSI_DIM}{mode_hint}{ANSI_RESET}"
        );
        (plain, rendered)
    } else {
        let plain = format!("{mode_lbl} <  {ro_txt}    [ {full_txt} ]  >  {mode_hint}");
        let rendered = format!(
            "{ANSI_DIM}{mode_lbl}{ANSI_RESET} <  {ANSI_DIM}{ro_txt}{ANSI_RESET}    {ANSI_BADGE}[ {full_txt} ]{ANSI_RESET}  >  {ANSI_DIM}{mode_hint}{ANSI_RESET}"
        );
        (plain, rendered)
    };
    lines.push(StyledLine::styled(
        mode_plain.chars().count(),
        mode_rendered,
    ));

    // Home / Workspace
    let home_lbl = if ru { "Папка:" } else { "Home:" };
    let edit_hint = if ru { "[d] изм." } else { "[d] edit" };
    let ws_raw = if snap.workspace.is_empty() {
        "—"
    } else {
        snap.workspace.as_str()
    };
    let ws_avail =
        max_width.saturating_sub(home_lbl.chars().count() + edit_hint.chars().count() + 3);
    let ws_display = truncate_chars(ws_raw, ws_avail.max(16));
    let home_plain = format!("{home_lbl} {ws_display}  {edit_hint}");
    let home_rendered =
        format!("{ANSI_DIM}{home_lbl}{ANSI_RESET} {ws_display}  {ANSI_DIM}{edit_hint}{ANSI_RESET}");
    lines.push(StyledLine::styled(
        home_plain.chars().count(),
        home_rendered,
    ));

    // Isolation
    let iso_lbl = if ru {
        "Изоляция:"
    } else {
        "Isolation:"
    };
    let (iso_val, iso_color) = if !snap.sandbox_enabled {
        ("OFF", ANSI_DIM)
    } else if snap.sandbox_network {
        ("WITH NETWORK", ANSI_YELLOW)
    } else {
        ("STRICT", ANSI_GREEN)
    };
    let iso_hint = if ru {
        "(i строгая · I с сетью — Docker/Podman)"
    } else {
        "(i strict · I with network — Docker/Podman)"
    };
    let iso_plain = format!("{iso_lbl} {iso_val}  {iso_hint}");
    let iso_rendered = format!(
        "{ANSI_DIM}{iso_lbl}{ANSI_RESET} {iso_color}{ANSI_BOLD}{iso_val}{ANSI_RESET}  {ANSI_DIM}{iso_hint}{ANSI_RESET}"
    );
    lines.push(StyledLine::styled(iso_plain.chars().count(), iso_rendered));

    // Remote control
    let rc_lbl = if ru {
        "Удалённый контроль:"
    } else {
        "Remote control:"
    };
    let (rc_val, rc_color) = if snap.remote_control {
        ("ON", ANSI_GREEN)
    } else {
        ("OFF", ANSI_YELLOW)
    };
    let rc_hint = if ru {
        "(c — переключить)"
    } else {
        "(c — toggle)"
    };
    let rc_plain = format!("{rc_lbl} {rc_val}  {rc_hint}");
    let rc_rendered = format!(
        "{ANSI_DIM}{rc_lbl}{ANSI_RESET} {rc_color}{ANSI_BOLD}{rc_val}{ANSI_RESET}  {ANSI_DIM}{rc_hint}{ANSI_RESET}"
    );
    lines.push(StyledLine::styled(rc_plain.chars().count(), rc_rendered));

    // Orchestrator
    let orch_lbl = if ru {
        "Оркестратор:"
    } else {
        "Orchestrator:"
    };
    let (orch_val, orch_color) = if snap.orchestrator_enabled {
        ("ON", ANSI_GREEN)
    } else {
        ("OFF", ANSI_DIM)
    };
    let orch_details = if snap.orchestrator_enabled {
        if ru {
            format!(
                "({} CLI · {} API · {} мод. · {} акт. · o — перекл.)",
                snap.orchestrator_harnesses,
                snap.orchestrator_endpoints,
                snap.orchestrator_models,
                snap.orchestrator_running
            )
        } else {
            format!(
                "({} CLI · {} API · {} models · {} running · o — toggle)",
                snap.orchestrator_harnesses,
                snap.orchestrator_endpoints,
                snap.orchestrator_models,
                snap.orchestrator_running
            )
        }
    } else if ru {
        "(o — переключить)".to_string()
    } else {
        "(o — toggle)".to_string()
    };
    let orch_plain = format!("{orch_lbl} {orch_val}  {orch_details}");
    let orch_rendered = format!(
        "{ANSI_DIM}{orch_lbl}{ANSI_RESET} {orch_color}{ANSI_BOLD}{orch_val}{ANSI_RESET}  {ANSI_DIM}{orch_details}{ANSI_RESET}"
    );
    lines.push(StyledLine::styled(
        orch_plain.chars().count(),
        orch_rendered,
    ));

    if !snap.online {
        lines.push(StyledLine::plain(""));
        let hint = if ru {
            "Запустите rhm-desktop или выполните: rhm start --funnel"
        } else {
            "Start rhm-desktop or run: rhm start --funnel"
        };
        let hint_rendered = format!("{ANSI_YELLOW}{hint}{ANSI_RESET}");
        lines.push(StyledLine::styled(hint.chars().count(), hint_rendered));
        let wait_msg = if ru {
            "Ожидание локального узла (автоподключение каждую 1с)..."
        } else {
            "Waiting for local node (auto-reconnecting every 1s)..."
        };
        lines.push(StyledLine::styled(
            wait_msg.chars().count(),
            format!("{ANSI_DIM}{wait_msg}{ANSI_RESET}"),
        ));
    }

    lines
}

/// Render a full TUI frame as an ANSI-styled string using `\r\n` line endings.
pub fn render_frame(state: &TuiState, cols: u16, _rows: u16) -> String {
    let width = (cols as usize).max(40);
    let ru = state.lang == UiLang::Ru;
    let mut out = String::with_capacity(4096);

    // Header
    let header_title = "Remote Harness MCP  ·  rhm";
    let lang_badge = format!("[{}]", state.lang.code());
    let gap = width
        .saturating_sub(header_title.chars().count() + lang_badge.chars().count())
        .max(2);
    out.push_str(&format!(
        "{ANSI_BOLD}{ANSI_CYAN}{header_title}{ANSI_RESET}{}{ANSI_DIM}{lang_badge}{ANSI_RESET}\r\n",
        " ".repeat(gap)
    ));
    out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));

    // QR code in right column when terminal is wide enough (>= 88 cols)
    let qr_lines = if cols >= QR_MIN_COLS {
        let payload = state.qr_payload();
        render_qr_half_blocks(&payload)
    } else {
        None
    };

    let qr_width = qr_lines
        .as_ref()
        .and_then(|lines| lines.first())
        .map(|first| first.chars().count())
        .unwrap_or(0);

    let show_qr = qr_lines.is_some() && qr_width > 0 && width >= qr_width + 44;
    let left_col_width = if show_qr {
        width.saturating_sub(qr_width + 2)
    } else {
        width
    };

    let left_lines = build_left_column(state, left_col_width);

    if show_qr {
        let qr = qr_lines.as_deref().unwrap_or(&[]);
        let total_rows = left_lines.len().max(qr.len());
        for idx in 0..total_rows {
            if let Some(left) = left_lines.get(idx) {
                out.push_str(&left.rendered);
                if left.plain_len < left_col_width {
                    out.push_str(&" ".repeat(left_col_width - left.plain_len));
                }
            } else {
                out.push_str(&" ".repeat(left_col_width));
            }
            if let Some(qr_row) = qr.get(idx) {
                out.push_str("  ");
                out.push_str(qr_row);
            }
            out.push_str("\r\n");
        }
    } else {
        for left in &left_lines {
            out.push_str(&left.rendered);
            out.push_str("\r\n");
        }
    }

    // Bottom block: divider + MCP endpoint + Token
    out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));

    let mcp_url = state.active_mcp_url();
    let ep_lbl = if ru {
        "MCP эндпоинт:"
    } else {
        "MCP endpoint:"
    };
    out.push_str(&format!(
        "{ANSI_DIM}{ep_lbl}{ANSI_RESET} {ANSI_CYAN}{mcp_url}{ANSI_RESET}\r\n"
    ));

    let tok_lbl = if ru { "Токен:" } else { "Token:" };
    let tok_display = if state.target.no_auth {
        "no-auth".to_string()
    } else if let Some(ref tok) = state.target.token {
        tok.clone()
    } else if ru {
        "(не найден)".to_string()
    } else {
        "(not found)".to_string()
    };
    out.push_str(&format!(
        "{ANSI_DIM}{tok_lbl}{ANSI_RESET} {tok_display}\r\n"
    ));

    // Inline Home editor or transient notice or help panel
    if state.editing_home {
        let prompt = if ru {
            "Новая рабочая папка (Enter — применить, Esc — отмена): "
        } else {
            "New home directory (Enter to apply, Esc to cancel): "
        };
        out.push_str(&format!(
            "\r\n{ANSI_YELLOW}{ANSI_BOLD}{prompt}{ANSI_RESET}{}_\r\n",
            state.home_input
        ));
    } else if let Some(ref msg) = state.notice {
        out.push_str(&format!("\r\n{ANSI_YELLOW}{msg}{ANSI_RESET}\r\n"));
    } else {
        out.push_str("\r\n");
    }

    if state.show_help {
        let help_text = if ru {
            "Горячие клавиши: Tab/←/→ режим · d папка · i/I изоляция · c удалённый контроль · o оркестратор · p пауза · r обновить · l EN/RU · q выход"
        } else {
            "Keys: Tab/Left/Right mode · d edit home · i strict / I net isolation · c remote control · o orchestrator · p pause · r refresh · l EN/RU · q quit"
        };
        out.push_str(&format!("{ANSI_DIM}{help_text}{ANSI_RESET}\r\n"));
    }

    // Hotkey bar
    let bar = if ru {
        "q выход   ? помощь   p пауза   d папка   i/I изоляция   c контроль   o оркестратор   r обновить   l EN/RU"
    } else {
        "q quit   ? help   p pause   d home   i/I isolation   c remote   o orchestrator   r refresh   l EN/RU"
    };
    out.push_str(&format!("{ANSI_BOLD}{bar}{ANSI_RESET}\r\n"));

    out
}

async fn poll_health(client: &Client, target: &ControlTarget) -> NodeSnapshot {
    let url = target.health_url();
    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(payload) => NodeSnapshot::from_health_json(&payload),
            Err(err) => NodeSnapshot::offline(Some(format!("invalid /health JSON: {err}"))),
        },
        Ok(resp) => NodeSnapshot::offline(Some(format!("HTTP {}", resp.status()))),
        Err(err) => NodeSnapshot::offline(Some(err.to_string())),
    }
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, Hide)?;
        Ok(Self { active: true })
    }

    fn leave(&mut self) {
        if self.active {
            self.active = false;
            let mut stdout = io::stdout();
            let _ = execute!(stdout, Show, LeaveAlternateScreen);
            let _ = terminal::disable_raw_mode();
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.leave();
    }
}

fn draw(state: &TuiState) -> Result<()> {
    let (cols, rows) = terminal::size().unwrap_or((100, 30));
    let frame = render_frame(state, cols, rows);
    let mut stdout = io::stdout();
    execute!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
    stdout.write_all(frame.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Launch the interactive console TUI attached to the running local node.
///
/// Never binds a listening port; polls `GET /health` every 1s and sends live
/// control switches via `POST /local/control`.
pub async fn run_tui(target: &ControlTarget) -> Result<()> {
    let client = Client::builder().timeout(Duration::from_secs(2)).build()?;
    let mut state = TuiState::new(target.clone());
    let mut guard = TerminalGuard::enter()?;

    let initial = poll_health(&client, target).await;
    state.apply_snapshot(initial);
    draw(&state)?;

    let mut last_poll = Instant::now();

    loop {
        if last_poll.elapsed() >= POLL_INTERVAL {
            let snap = poll_health(&client, target).await;
            state.apply_snapshot(snap);
            last_poll = Instant::now();
            draw(&state)?;
        }

        if event::poll(EVENT_POLL_STEP)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(&client, &mut state, key).await? {
                        break;
                    }
                    last_poll = Instant::now();
                    draw(&state)?;
                }
                Event::Resize(_, _) => {
                    draw(&state)?;
                }
                _ => {}
            }
        }
    }

    guard.leave();
    Ok(())
}

/// Handle a single keypress. Returns `Ok(true)` when the TUI should exit.
async fn handle_key(client: &Client, state: &mut TuiState, key: KeyEvent) -> Result<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    {
        return Ok(true);
    }

    if state.editing_home {
        match key.code {
            KeyCode::Esc => {
                state.editing_home = false;
                state.home_input.clear();
                state.notice = None;
            }
            KeyCode::Enter => {
                let path = state.home_input.trim().to_string();
                state.editing_home = false;
                state.home_input.clear();
                if !path.is_empty() {
                    apply_control(client, state, json!({ "action": "cd", "path": path })).await;
                }
            }
            KeyCode::Backspace => {
                state.home_input.pop();
            }
            KeyCode::Char(c) => {
                state.home_input.push(c);
            }
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Esc => return Ok(true),
        KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
            if state.snapshot.online {
                let next_mode = if state.snapshot.read_only {
                    "full"
                } else {
                    "read_only"
                };
                apply_control(
                    client,
                    state,
                    json!({ "action": "mode", "mode": next_mode }),
                )
                .await;
            }
        }
        KeyCode::Char(raw) => match normalize_hotkey(raw) {
            'q' | 'Q' => return Ok(true),
            '?' => {
                state.show_help = !state.show_help;
            }
            'l' | 'L' => {
                state.lang = state.lang.toggle();
                state.lang_overridden = true;
            }
            'r' | 'R' => {
                let snap = poll_health(client, &state.target).await;
                state.apply_snapshot(snap);
                state.notice = Some(if state.lang == UiLang::Ru {
                    "Обновлено".to_string()
                } else {
                    "Refreshed".to_string()
                });
            }
            'p' | 'P' => {
                if state.snapshot.online {
                    let action = if state.snapshot.paused {
                        "resume"
                    } else {
                        "pause"
                    };
                    apply_control(client, state, json!({ "action": action })).await;
                }
            }
            'd' | 'D' => {
                if state.snapshot.online {
                    state.editing_home = true;
                    state.home_input = state.snapshot.workspace.clone();
                    state.notice = None;
                }
            }
            'i' => {
                if state.snapshot.online {
                    let is_strict =
                        state.snapshot.sandbox_enabled && !state.snapshot.sandbox_network;
                    let (enabled, network) = if is_strict {
                        (false, false)
                    } else {
                        (true, false)
                    };
                    apply_control(
                        client,
                        state,
                        json!({ "action": "sandbox", "enabled": enabled, "network": network }),
                    )
                    .await;
                }
            }
            'I' => {
                if state.snapshot.online {
                    let is_net = state.snapshot.sandbox_enabled && state.snapshot.sandbox_network;
                    let (enabled, network) = if is_net { (false, false) } else { (true, true) };
                    apply_control(
                        client,
                        state,
                        json!({ "action": "sandbox", "enabled": enabled, "network": network }),
                    )
                    .await;
                }
            }
            'c' | 'C' if state.snapshot.online => {
                let next = !state.snapshot.remote_control;
                apply_control(
                    client,
                    state,
                    json!({ "action": "remote_control", "enabled": next }),
                )
                .await;
            }
            'o' | 'O' if state.snapshot.online => {
                let next = !state.snapshot.orchestrator_enabled;
                apply_control(
                    client,
                    state,
                    json!({
                        "action": "orchestrator",
                        "op": "set_enabled",
                        "enabled": next
                    }),
                )
                .await;
            }
            _ => {}
        },
        _ => {}
    }

    Ok(false)
}

async fn apply_control(client: &Client, state: &mut TuiState, args: Value) {
    match call_node_control(&state.target, args).await {
        Ok(res) => {
            state.notice = res
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let snap = poll_health(client, &state.target).await;
            state.apply_snapshot(snap);
        }
        Err(err) => {
            state.notice = Some(format!("Error: {err}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target() -> ControlTarget {
        ControlTarget {
            host: "127.0.0.1".to_string(),
            port: 18096,
            token: Some("tok-123456".to_string()),
            no_auth: false,
        }
    }

    fn sample_online_state(lang: UiLang) -> TuiState {
        let mut state = TuiState::new(sample_target());
        state.lang = lang;
        state.lang_overridden = true;
        state.snapshot = NodeSnapshot {
            online: true,
            node_name: "Matebook-Win".to_string(),
            version: Some("0.1.0".to_string()),
            read_only: false,
            paused: false,
            remote_control: true,
            sandbox_enabled: false,
            sandbox_network: false,
            workspace: r"D:\MyProjects\remote-harness-mcp-rs".to_string(),
            usage_today: 42,
            active_sse_sessions: 1,
            public_url: Some("https://matebook.tail123.ts.net".to_string()),
            language: Some("en".to_string()),
            orchestrator_enabled: false,
            orchestrator_harnesses: 0,
            orchestrator_endpoints: 0,
            orchestrator_models: 0,
            orchestrator_running: 0,
            error: None,
        };
        state
    }

    #[test]
    fn qr_half_block_rendering_produces_valid_block_grid() {
        let lines = render_qr_half_blocks("https://matebook.tail123.ts.net/mcp?token=abc123")
            .expect("QR should render");
        assert!(lines.len() >= 10, "QR should have multiple half-block rows");

        let expected_width = lines[0].chars().count();
        assert!(expected_width >= 23);
        for line in &lines {
            assert_eq!(line.chars().count(), expected_width);
            assert!(
                line.chars().all(|c| matches!(c, '▀' | '▄' | '█' | ' ')),
                "unexpected character in QR line: {line}"
            );
        }

        // Top quiet zone row must have top pixel lit across the entire width.
        assert!(
            lines[0].chars().all(|c| matches!(c, '█' | '▀')),
            "top quiet zone must be lit"
        );
    }

    #[test]
    fn cyrillic_hotkeys_normalize_to_latin() {
        assert_eq!(normalize_hotkey('й'), 'q');
        assert_eq!(normalize_hotkey('Й'), 'Q');
        assert_eq!(normalize_hotkey('в'), 'd');
        assert_eq!(normalize_hotkey('ш'), 'i');
        assert_eq!(normalize_hotkey('Ш'), 'I');
        assert_eq!(normalize_hotkey('с'), 'c');
        assert_eq!(normalize_hotkey('з'), 'p');
        assert_eq!(normalize_hotkey('к'), 'r');
        assert_eq!(normalize_hotkey('д'), 'l');
        assert_eq!(normalize_hotkey('щ'), 'o');
        assert_eq!(normalize_hotkey('Щ'), 'O');
        assert_eq!(normalize_hotkey('q'), 'q');
        assert_eq!(normalize_hotkey('?'), '?');
    }

    #[test]
    fn health_json_parses_orchestrator_fields_and_renders_en_ru() {
        let snap = NodeSnapshot::from_health_json(&json!({
            "server_name": "Matebook-Win",
            "orchestrator_enabled": true,
            "orchestrator_harnesses": 2,
            "orchestrator_endpoints": 1,
            "orchestrator_models": 5,
            "orchestrator_running": 1
        }));
        assert!(snap.orchestrator_enabled);
        assert_eq!(snap.orchestrator_harnesses, 2);
        assert_eq!(snap.orchestrator_endpoints, 1);
        assert_eq!(snap.orchestrator_models, 5);
        assert_eq!(snap.orchestrator_running, 1);

        let mut state = sample_online_state(UiLang::En);
        state.snapshot = snap;
        let frame_en = render_frame(&state, 110, 32);
        assert!(frame_en.contains("Orchestrator:"));
        assert!(frame_en.contains("2 CLI"));
        assert!(frame_en.contains("5 models"));

        state.lang = UiLang::Ru;
        let frame_ru = render_frame(&state, 110, 32);
        assert!(frame_ru.contains("Оркестратор:"));
        assert!(frame_ru.contains("5 мод."));
    }

    #[test]
    fn render_frame_online_en_and_ru_include_expected_fields_and_qr() {
        let state_en = sample_online_state(UiLang::En);
        let wide_en = render_frame(&state_en, 110, 32);
        assert!(wide_en.contains("Remote Harness MCP  ·  rhm"));
        assert!(wide_en.contains("● ONLINE"));
        assert!(wide_en.contains("Matebook-Win"));
        assert!(wide_en.contains("42"));
        assert!(wide_en.contains("Funnel:"));
        assert!(wide_en.contains("[ Full access ]"));
        assert!(wide_en.contains("Isolation:"));
        assert!(wide_en.contains("Remote control:"));
        assert!(wide_en.contains("https://matebook.tail123.ts.net/mcp"));
        assert!(wide_en.contains("tok-123456"));
        assert!(
            wide_en.contains('▀') || wide_en.contains('▄') || wide_en.contains('█'),
            "wide frame should include QR half-blocks"
        );

        // Narrow frame (< 88 cols) omits QR code.
        let narrow_en = render_frame(&state_en, 72, 32);
        assert!(narrow_en.contains("● ONLINE"));
        assert!(!narrow_en.contains('▀'));

        // Russian frame
        let state_ru = sample_online_state(UiLang::Ru);
        let wide_ru = render_frame(&state_ru, 110, 32);
        assert!(wide_ru.contains("[RU]"));
        assert!(wide_ru.contains("Статус:"));
        assert!(wide_ru.contains("[ Полный доступ ]"));
        assert!(wide_ru.contains("Изоляция:"));
        assert!(wide_ru.contains("Удалённый контроль:"));
        assert!(wide_ru.contains("MCP эндпоинт:"));
    }

    #[test]
    fn render_frame_offline_en_and_ru_show_hint_and_status() {
        let mut state = TuiState::new(sample_target());
        state.lang = UiLang::En;
        state.lang_overridden = true;
        state.snapshot = NodeSnapshot::offline(Some("connection refused".to_string()));

        let frame_en = render_frame(&state, 100, 30);
        assert!(frame_en.contains("○ OFFLINE"));
        assert!(frame_en.contains("Start rhm-desktop or run: rhm start --funnel"));
        assert!(frame_en.contains("http://127.0.0.1:18096/mcp"));

        state.lang = UiLang::Ru;
        let frame_ru = render_frame(&state, 100, 30);
        assert!(frame_ru.contains("○ OFFLINE"));
        assert!(frame_ru.contains("Запустите rhm-desktop или выполните: rhm start --funnel"));
    }

    #[test]
    fn render_frame_paused_and_no_auth_display_correctly() {
        let mut state = sample_online_state(UiLang::En);
        state.snapshot.paused = true;
        state.snapshot.read_only = true;
        state.snapshot.sandbox_enabled = true;
        state.snapshot.sandbox_network = true;
        state.snapshot.remote_control = false;
        state.target.no_auth = true;
        state.target.token = None;

        let frame = render_frame(&state, 100, 30);
        assert!(frame.contains("● PAUSED"));
        assert!(frame.contains("[ Read-only ]"));
        assert!(frame.contains("WITH NETWORK"));
        assert!(frame.contains("Token:\x1b[0m no-auth"));
        assert_eq!(state.qr_payload(), "https://matebook.tail123.ts.net/mcp");
    }
}
