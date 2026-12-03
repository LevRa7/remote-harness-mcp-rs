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
use tokio::sync::mpsc;

use crate::cli_control::{call_node_control, ControlTarget};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const ORCH_POLL_INTERVAL: Duration = Duration::from_secs(3);
const EVENT_POLL_STEP: Duration = Duration::from_millis(80);
const QR_MIN_COLS: u16 = 88;
const MAX_PARALLEL_MIN: usize = 1;
const MAX_PARALLEL_MAX: usize = 8;
const DETAIL_MODELS_PREVIEW: usize = 6;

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

/// Active top-level TUI tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiTab {
    Dashboard,
    Orchestrator,
}

/// Summary of a single CLI harness in the Orchestrator tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorHarnessInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub detected: bool,
    pub command: String,
    pub version: Option<String>,
    pub providers: Vec<String>,
    pub discovered_models: Vec<String>,
    pub allowed_models: Vec<String>,
    pub default_model: Option<String>,
}

impl OrchestratorHarnessInfo {
    /// Return the next model in `discovered_models` after `default_model`
    /// (wrapping around to the first entry, or `None` when none are discovered).
    pub fn next_default_model(&self) -> Option<String> {
        if self.discovered_models.is_empty() {
            return None;
        }
        let next_idx = match self.default_model.as_deref() {
            Some(cur) => self
                .discovered_models
                .iter()
                .position(|m| m == cur)
                .map(|idx| (idx + 1) % self.discovered_models.len())
                .unwrap_or(0),
            None => 0,
        };
        self.discovered_models.get(next_idx).cloned()
    }
}

/// Summary of a configured HTTP API endpoint in the Orchestrator tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorEndpointInfo {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub enabled: bool,
    pub discovered_models: Vec<String>,
    pub default_model: Option<String>,
}

/// Snapshot of live Orchestrator state fetched from `POST /local/control`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestratorSnapshot {
    pub loaded: bool,
    pub enabled: bool,
    pub max_parallel_runs: usize,
    pub default_timeout_sec: u64,
    pub cli_harnesses: Vec<OrchestratorHarnessInfo>,
    pub api_endpoints: Vec<OrchestratorEndpointInfo>,
    pub state_revision: u64,
    pub error: Option<String>,
}

impl Default for OrchestratorSnapshot {
    fn default() -> Self {
        Self {
            loaded: false,
            enabled: false,
            max_parallel_runs: 3,
            default_timeout_sec: 600,
            cli_harnesses: Vec::new(),
            api_endpoints: Vec::new(),
            state_revision: 0,
            error: None,
        }
    }
}

fn parse_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_optional_nonempty(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

impl OrchestratorSnapshot {
    pub fn with_error(error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::default()
        }
    }

    /// Parse an Orchestrator snapshot from either a flat `op: "get"` / `op: "list"`
    /// payload or a mutation response containing a nested `"snapshot"` object.
    pub fn from_json(payload: &Value) -> Self {
        let root = payload
            .get("snapshot")
            .filter(|v| v.is_object())
            .unwrap_or(payload);

        let enabled = root
            .get("enabled")
            .or_else(|| payload.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_parallel_runs = root
            .get("max_parallel_runs")
            .or_else(|| payload.get("max_parallel_runs"))
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(MAX_PARALLEL_MIN, MAX_PARALLEL_MAX))
            .unwrap_or(3);
        let default_timeout_sec = root
            .get("default_timeout_sec")
            .and_then(Value::as_u64)
            .unwrap_or(600);
        let state_revision = root
            .get("state_revision")
            .or_else(|| payload.get("state_revision"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let cli_harnesses = root
            .get("cli_harnesses")
            .or_else(|| payload.get("cli_harnesses"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let id = parse_optional_nonempty(item.get("id"))?;
                        let name =
                            parse_optional_nonempty(item.get("name")).unwrap_or_else(|| id.clone());
                        Some(OrchestratorHarnessInfo {
                            id,
                            name,
                            enabled: item
                                .get("enabled")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            detected: item
                                .get("detected")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            command: item
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string(),
                            version: parse_optional_nonempty(item.get("version")),
                            providers: parse_string_array(item.get("providers")),
                            discovered_models: parse_string_array(item.get("discovered_models")),
                            allowed_models: parse_string_array(item.get("allowed_models")),
                            default_model: parse_optional_nonempty(item.get("default_model")),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let api_endpoints = root
            .get("api_endpoints")
            .or_else(|| payload.get("api_endpoints"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let id = parse_optional_nonempty(item.get("id"))?;
                        let name =
                            parse_optional_nonempty(item.get("name")).unwrap_or_else(|| id.clone());
                        Some(OrchestratorEndpointInfo {
                            id,
                            name,
                            base_url: item
                                .get("base_url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string(),
                            enabled: item
                                .get("enabled")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            discovered_models: parse_string_array(item.get("discovered_models")),
                            default_model: parse_optional_nonempty(item.get("default_model")),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Self {
            loaded: true,
            enabled,
            max_parallel_runs,
            default_timeout_sec,
            cli_harnesses,
            api_endpoints,
            state_revision,
            error: None,
        }
    }
}

/// In-flight background orchestrator request indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchPendingOp {
    Loading,
    Scanning,
    Updating,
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
    pub active_tab: TuiTab,
    pub orchestrator: OrchestratorSnapshot,
    pub selected_harness: usize,
    pub orch_pending: Option<OrchPendingOp>,
}

impl TuiState {
    pub fn new(target: ControlTarget) -> Self {
        let env_lang_override = std::env::var("RHM_LANG")
            .ok()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        Self {
            snapshot: NodeSnapshot::offline(None),
            lang: UiLang::detect_initial(),
            lang_overridden: env_lang_override,
            show_help: false,
            editing_home: false,
            home_input: String::new(),
            notice: None,
            target,
            active_tab: TuiTab::Dashboard,
            orchestrator: OrchestratorSnapshot::default(),
            selected_harness: 0,
            orch_pending: None,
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

    pub fn apply_orchestrator_snapshot(&mut self, snap: OrchestratorSnapshot) {
        let preserve_existing = !snap.loaded && snap.error.is_some() && self.orchestrator.loaded;
        if preserve_existing {
            self.orchestrator.error = snap.error;
        } else {
            self.orchestrator = snap;
        }
        if self.orchestrator.cli_harnesses.is_empty() {
            self.selected_harness = 0;
        } else {
            self.selected_harness = self
                .selected_harness
                .min(self.orchestrator.cli_harnesses.len() - 1);
        }
    }

    fn select_prev_harness(&mut self) {
        self.selected_harness = self.selected_harness.saturating_sub(1);
    }

    fn select_next_harness(&mut self) {
        if !self.orchestrator.cli_harnesses.is_empty()
            && self.selected_harness + 1 < self.orchestrator.cli_harnesses.len()
        {
            self.selected_harness += 1;
        }
    }

    /// Handle `Esc` navigation (outside inline home-directory editing).
    /// Closes help first, switches back to Dashboard from Orchestrator, and
    /// only returns `true` (quit) when on Dashboard with help closed.
    pub fn handle_escape(&mut self) -> bool {
        if self.show_help {
            self.show_help = false;
            false
        } else if self.active_tab == TuiTab::Orchestrator {
            self.active_tab = TuiTab::Dashboard;
            false
        } else {
            true
        }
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
        'ы' => 's',
        'Ы' => 'S',
        'о' => 'j',
        'О' => 'J',
        'л' => 'k',
        'Л' => 'K',
        'х' | 'Х' => '[',
        'ъ' | 'Ъ' => ']',
        'ь' => 'm',
        'Ь' => 'M',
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

fn pad_right_chars(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let truncated = truncate_chars(text, width);
    let len = truncated.chars().count();
    if len >= width {
        truncated
    } else {
        format!("{truncated}{}", " ".repeat(width - len))
    }
}

/// Count visible characters in a string, ignoring ANSI CSI escape sequences.
fn visible_char_count(s: &str) -> usize {
    let mut count = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for esc_c in chars.by_ref() {
                if ('@'..='~').contains(&esc_c) {
                    break;
                }
            }
        } else {
            count += 1;
        }
    }
    count
}

/// Truncate an ANSI-styled line to at most `max_cols` visible characters,
/// preserving ANSI CSI escape sequences and appending `ANSI_RESET` if truncated.
fn truncate_ansi_line(line: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if visible_char_count(line) <= max_cols {
        return line.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let keep = max_cols - 1;
    let mut out = String::with_capacity(line.len());
    let mut kept = 0usize;
    let mut saw_ansi = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            saw_ansi = true;
            out.push(c);
            if let Some(bracket) = chars.next() {
                out.push(bracket);
            }
            for esc_c in chars.by_ref() {
                out.push(esc_c);
                if ('@'..='~').contains(&esc_c) {
                    break;
                }
            }
        } else if kept < keep {
            out.push(c);
            kept += 1;
            if kept == keep {
                break;
            }
        }
    }
    out.push('…');
    if saw_ansi {
        out.push_str(ANSI_RESET);
    }
    out
}

/// Strictly clamp a rendered frame to at most `rows` lines and `cols` visible
/// characters per line (omitting a trailing `\r\n` so the bottom row never scrolls).
fn clamp_frame(frame: &str, cols: u16, rows: u16) -> String {
    let max_cols = cols as usize;
    let max_rows = rows as usize;
    let mut lines: Vec<&str> = frame
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    if matches!(lines.last(), Some(last) if last.is_empty()) {
        lines.pop();
    }
    if max_rows > 0 && lines.len() > max_rows {
        lines.truncate(max_rows);
    }
    if max_cols > 0 {
        lines
            .into_iter()
            .map(|l| truncate_ansi_line(l, max_cols))
            .collect::<Vec<_>>()
            .join("\r\n")
    } else {
        lines.join("\r\n")
    }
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

fn render_tab_bar(state: &TuiState) -> String {
    let ru = state.lang == UiLang::Ru;
    let dash_lbl = if ru {
        "[1] Дашборд"
    } else {
        "[1] Dashboard"
    };
    let orch_lbl = if ru {
        "[2] Оркестратор"
    } else {
        "[2] Orchestrator"
    };
    match state.active_tab {
        TuiTab::Dashboard => {
            format!("{ANSI_BADGE}{dash_lbl}{ANSI_RESET}   {ANSI_DIM}{orch_lbl}{ANSI_RESET}")
        }
        TuiTab::Orchestrator => {
            format!("{ANSI_DIM}{dash_lbl}{ANSI_RESET}   {ANSI_BADGE}{orch_lbl}{ANSI_RESET}")
        }
    }
}

fn format_models_preview(models: &[String], ru: bool) -> String {
    if models.is_empty() {
        return "—".to_string();
    }
    let shown: Vec<&str> = models
        .iter()
        .take(DETAIL_MODELS_PREVIEW)
        .map(String::as_str)
        .collect();
    if models.len() > DETAIL_MODELS_PREVIEW {
        let extra = models.len() - DETAIL_MODELS_PREVIEW;
        let more = if ru { "ещё" } else { "more" };
        format!("{} (+{extra} {more})", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

fn format_harness_model_summary(h: &OrchestratorHarnessInfo, ru: bool) -> String {
    let discovered = h.discovered_models.len();
    let count_part = if !h.allowed_models.is_empty() {
        format!("{}/{discovered}", h.allowed_models.len())
    } else if discovered > 0 {
        if ru {
            format!("все ({discovered})")
        } else {
            format!("all ({discovered})")
        }
    } else if ru {
        "0 мод.".to_string()
    } else {
        "0 models".to_string()
    };
    match h.default_model.as_deref() {
        Some(def) => format!("{count_part} · {def}"),
        None => count_part,
    }
}

fn push_clamped_line(out: &mut String, styled_row: &str, width: usize) {
    out.push_str(&truncate_ansi_line(styled_row, width));
    out.push_str(ANSI_RESET);
    out.push_str("\r\n");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailMode {
    None,
    Compact,
    Full,
}

fn render_orchestrator_tab(out: &mut String, state: &TuiState, width: usize, rows: u16) {
    let ru = state.lang == UiLang::Ru;
    let orch = &state.orchestrator;
    let enabled = if orch.loaded {
        orch.enabled
    } else {
        state.snapshot.orchestrator_enabled
    };
    let (orch_val, orch_color) = if enabled {
        ("ON", ANSI_GREEN)
    } else {
        ("OFF", ANSI_DIM)
    };

    let orch_lbl = if ru {
        "Оркестратор:"
    } else {
        "Orchestrator:"
    };
    let par_lbl = if ru {
        "Макс. параллельно:"
    } else {
        "Max parallel:"
    };
    let par_hint = if ru {
        "(+/- или [/])"
    } else {
        "(+/- or [/])"
    };
    let scan_hint = if ru { "Скан: [s]" } else { "Rescan: [s]" };
    let run_lbl = if ru { "Активно:" } else { "Running:" };

    let ctrl_plain = format!(
        "{orch_lbl} {orch_val} (o)   {par_lbl} {} {par_hint}   {scan_hint}   {run_lbl} {}",
        orch.max_parallel_runs, state.snapshot.orchestrator_running
    );
    let ctrl_rows = if ctrl_plain.chars().count() <= width {
        let row = format!(
            "{ANSI_DIM}{orch_lbl}{ANSI_RESET} {orch_color}{ANSI_BOLD}{orch_val}{ANSI_RESET} {ANSI_DIM}(o){ANSI_RESET}   \
             {ANSI_DIM}{par_lbl}{ANSI_RESET} {ANSI_BOLD}{}{ANSI_RESET} {ANSI_DIM}{par_hint}{ANSI_RESET}   \
             {ANSI_DIM}{scan_hint}{ANSI_RESET}   \
             {ANSI_DIM}{run_lbl}{ANSI_RESET} {ANSI_BOLD}{}{ANSI_RESET}",
            orch.max_parallel_runs, state.snapshot.orchestrator_running
        );
        push_clamped_line(out, &row, width);
        1usize
    } else {
        let line1 = truncate_chars(
            &format!(
                "{orch_lbl} {orch_val} (o)  {par_lbl} {} {par_hint}",
                orch.max_parallel_runs
            ),
            width,
        );
        let line2 = truncate_chars(
            &format!(
                "{scan_hint}  {run_lbl} {}",
                state.snapshot.orchestrator_running
            ),
            width,
        );
        push_clamped_line(out, &format!("{ANSI_BOLD}{line1}"), width);
        push_clamped_line(out, &format!("{ANSI_DIM}{line2}"), width);
        2usize
    };

    let banner_rows = if !state.snapshot.online {
        let msg = if ru {
            "○ OFFLINE — локальный узел недоступен (ожидание подключения...)"
        } else {
            "○ OFFLINE — local node unreachable (waiting to reconnect...)"
        };
        push_clamped_line(
            out,
            &format!("{ANSI_RED}{ANSI_BOLD}{}", truncate_chars(msg, width)),
            width,
        );
        1usize
    } else if let Some(pending) = state.orch_pending {
        let (color, msg) = match pending {
            OrchPendingOp::Scanning => (
                ANSI_YELLOW,
                if ru {
                    "Сканирование…"
                } else {
                    "Scanning…"
                },
            ),
            OrchPendingOp::Loading => (
                ANSI_CYAN,
                if ru {
                    "Загрузка…"
                } else {
                    "Loading…"
                },
            ),
            OrchPendingOp::Updating => (
                ANSI_YELLOW,
                if ru {
                    "Обновление…"
                } else {
                    "Updating…"
                },
            ),
        };
        push_clamped_line(out, &format!("{color}{msg}"), width);
        1usize
    } else if let Some(ref err) = orch.error {
        push_clamped_line(
            out,
            &format!("{ANSI_YELLOW}{}", truncate_chars(err, width)),
            width,
        );
        1usize
    } else if !orch.loaded {
        let loading = if ru {
            "Загрузка…"
        } else {
            "Loading…"
        };
        push_clamped_line(out, &format!("{ANSI_DIM}{loading}"), width);
        1usize
    } else {
        0usize
    };

    // Dynamically budget fixed chrome rows so Tab 2 fits 24-30 row terminals cleanly.
    // Top fixed rows: 3 (header + tab bar + divider) + ctrl_rows + banner_rows
    //                 + 3 (divider + harnesses section title + column header)
    let total_rows = if rows > 0 { rows as usize } else { 30 };
    let top_fixed = 3 + ctrl_rows + banner_rows + 3;
    let bottom_fixed = 1 + usize::from(state.show_help) + usize::from(state.notice.is_some());
    let mut body_budget = total_rows.saturating_sub(top_fixed + bottom_fixed);

    let total_h = orch.cli_harnesses.len();
    let min_h = if total_h == 0 { 1 } else { total_h.min(3) };

    let has_selected = orch.cli_harnesses.get(state.selected_harness).is_some();
    let detail_mode = if has_selected {
        if body_budget >= min_h + 5 {
            body_budget -= 5;
            DetailMode::Full
        } else if body_budget >= min_h + 3 {
            body_budget -= 3;
            DetailMode::Compact
        } else {
            DetailMode::None
        }
    } else {
        DetailMode::None
    };

    let (ep_shown, ep_more) = if !orch.api_endpoints.is_empty() {
        let total_ep = orch.api_endpoints.len();
        let h_reserve = if total_h > min_h { min_h + 1 } else { min_h };
        let ep_avail = body_budget.saturating_sub(h_reserve);
        if ep_avail >= 3 {
            if total_ep <= 4 && 2 + total_ep <= ep_avail {
                body_budget -= 2 + total_ep;
                (total_ep, false)
            } else if ep_avail >= 4 {
                let shown = (ep_avail - 3).clamp(1, 4);
                let more = total_ep > shown;
                body_budget -= 2 + shown + usize::from(more);
                (shown, more)
            } else {
                body_budget -= 3;
                (1, false)
            }
        } else {
            (0, false)
        }
    } else {
        (0, false)
    };

    out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));

    // CLI Harnesses section
    let detected_h = orch.cli_harnesses.iter().filter(|h| h.detected).count();
    let h_title = if ru {
        format!("CLI-харнессы ({detected_h} найдено / {total_h} всего)")
    } else {
        format!("CLI Harnesses ({detected_h} detected / {total_h} total)")
    };
    push_clamped_line(
        out,
        &format!("{ANSI_BOLD}{ANSI_CYAN}{}", truncate_chars(&h_title, width)),
        width,
    );

    // Column widths computed safely for any terminal width (including narrow rem < 18)
    let prefix_w = 6; // "> [x] "
    let id_w = if width >= 72 { 11 } else { 9 };
    let status_w = if width >= 96 {
        20
    } else if width >= 72 {
        15
    } else {
        11
    };
    let base_w = prefix_w + id_w + 1 + status_w;
    let rem = width.saturating_sub(base_w);
    let (prov_w, models_w) = if rem >= 19 {
        let inner = rem.saturating_sub(2);
        let pw = (inner * 44) / 100;
        let mw = inner.saturating_sub(pw);
        (pw, mw)
    } else if rem >= 6 {
        let inner = rem.saturating_sub(2);
        let pw = inner / 2;
        let mw = inner.saturating_sub(pw);
        (pw, mw)
    } else if rem >= 2 {
        (0, rem - 1)
    } else {
        (0, 0)
    };

    let (col_h, col_s, col_p, col_m) = if ru {
        ("Харнесс", "Статус", "Провайдеры", "Модели")
    } else {
        ("Harness", "Status", "Providers", "Models")
    };
    let mut hdr = format!(
        "      {} {}",
        pad_right_chars(col_h, id_w),
        pad_right_chars(col_s, status_w)
    );
    if prov_w > 0 {
        hdr.push(' ');
        hdr.push_str(&pad_right_chars(col_p, prov_w));
    }
    if models_w > 0 {
        hdr.push(' ');
        hdr.push_str(&pad_right_chars(col_m, models_w));
    }
    push_clamped_line(
        out,
        &format!("{ANSI_DIM}{}", truncate_chars(&hdr, width)),
        width,
    );

    let leftover_rows = if orch.cli_harnesses.is_empty() {
        let empty_msg = if ru {
            "  (CLI-харнессы не найдены — нажмите s для сканирования)"
        } else {
            "  (no CLI harnesses found — press s to scan)"
        };
        push_clamped_line(
            out,
            &format!("{ANSI_DIM}{}", truncate_chars(empty_msg, width)),
            width,
        );
        body_budget.saturating_sub(1)
    } else {
        let (max_visible, show_range_hint, leftover) = if total_h <= body_budget {
            (total_h, false, body_budget - total_h)
        } else if body_budget >= 2 {
            (body_budget - 1, true, 0)
        } else {
            (body_budget.max(1), false, 0)
        };
        let selected = state.selected_harness.min(total_h - 1);
        let start = if total_h <= max_visible || selected < max_visible / 2 {
            0
        } else {
            (selected - max_visible / 2).min(total_h - max_visible)
        };
        let end = (start + max_visible).min(total_h);

        for (idx, h) in orch.cli_harnesses.iter().enumerate().take(end).skip(start) {
            let is_sel = idx == selected;
            let cursor = if is_sel { ">" } else { " " };
            let (check, check_color) = if h.enabled {
                ("[x]", ANSI_GREEN)
            } else {
                ("[ ]", ANSI_DIM)
            };
            let id_col = pad_right_chars(&h.id, id_w);
            let (status_raw, status_color) = if h.detected {
                let tag = if ru { "НАЙДЕН" } else { "DETECTED" };
                let text = match h.version.as_deref() {
                    Some(v) => format!("{tag} {v}"),
                    None => tag.to_string(),
                };
                (text, ANSI_GREEN)
            } else {
                (
                    if ru { "не найден" } else { "not found" }.to_string(),
                    ANSI_DIM,
                )
            };
            let status_col = pad_right_chars(&status_raw, status_w);

            let prov_raw = if h.providers.is_empty() {
                "—".to_string()
            } else {
                h.providers.join(", ")
            };
            let prov_col = if prov_w > 0 {
                format!(" {}", pad_right_chars(&prov_raw, prov_w))
            } else {
                String::new()
            };

            let models_raw = format_harness_model_summary(h, ru);
            let models_col = if models_w > 0 {
                format!(" {}", pad_right_chars(&models_raw, models_w))
            } else {
                String::new()
            };

            let (cur_style, id_style) = if is_sel {
                (ANSI_BADGE, ANSI_BOLD)
            } else {
                (ANSI_DIM, "")
            };
            let row = format!(
                "{cur_style}{cursor}{ANSI_RESET} {check_color}{check}{ANSI_RESET} \
                 {id_style}{id_col}{ANSI_RESET} {status_color}{status_col}{ANSI_RESET}\
                 {ANSI_CYAN}{prov_col}{ANSI_RESET}{models_col}"
            );
            push_clamped_line(out, &row, width);
        }

        if show_range_hint && (end < total_h || start > 0) {
            let range_hint = if ru {
                format!("  … показаны {}-{} из {total_h}", start + 1, end)
            } else {
                format!("  … showing {}-{} of {total_h}", start + 1, end)
            };
            push_clamped_line(
                out,
                &format!("{ANSI_DIM}{}", truncate_chars(&range_hint, width)),
                width,
            );
        }
        leftover
    };

    // Selected-harness detail footer
    if detail_mode != DetailMode::None {
        if let Some(sel) = orch.cli_harnesses.get(state.selected_harness) {
            out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));
            let sel_lbl = if ru { "Выбрано:" } else { "Selected:" };
            let title = if sel.name.is_empty() || sel.name == sel.id {
                sel.id.clone()
            } else {
                format!("{} ({})", sel.id, sel.name)
            };
            let sel_row = format!(
                "{ANSI_DIM}{sel_lbl}{ANSI_RESET} {ANSI_BOLD}{}{ANSI_RESET}",
                truncate_chars(&title, width.saturating_sub(sel_lbl.chars().count() + 1))
            );
            push_clamped_line(out, &sel_row, width);

            if detail_mode == DetailMode::Full {
                let bin_lbl = if ru { "Бинарник:" } else { "Binary:" };
                let bin_val = if sel.command.is_empty() {
                    "—"
                } else {
                    sel.command.as_str()
                };
                let bin_avail = width.saturating_sub(bin_lbl.chars().count() + 1);
                let bin_row = format!(
                    "{ANSI_DIM}{bin_lbl}{ANSI_RESET} {}",
                    truncate_chars(bin_val, bin_avail)
                );
                push_clamped_line(out, &bin_row, width);

                let prov_lbl = if ru {
                    "Провайдеры:"
                } else {
                    "Providers:"
                };
                let prov_val = if sel.providers.is_empty() {
                    "—".to_string()
                } else {
                    sel.providers.join(", ")
                };
                let prov_avail = width.saturating_sub(prov_lbl.chars().count() + 1);
                let prov_row = format!(
                    "{ANSI_DIM}{prov_lbl}{ANSI_RESET} {ANSI_CYAN}{}{ANSI_RESET}",
                    truncate_chars(&prov_val, prov_avail)
                );
                push_clamped_line(out, &prov_row, width);
            }

            let mod_lbl = if ru { "Модели:" } else { "Models:" };
            let mod_val = format_models_preview(&sel.discovered_models, ru);
            let mod_avail = width.saturating_sub(mod_lbl.chars().count() + 1);
            let mod_row = format!(
                "{ANSI_DIM}{mod_lbl}{ANSI_RESET} {}",
                truncate_chars(&mod_val, mod_avail)
            );
            push_clamped_line(out, &mod_row, width);
        }
    }

    // Compact API endpoints section (when configured and budget permits)
    if ep_shown > 0 {
        out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));
        let ep_title = if ru {
            format!("API-эндпоинты ({})", orch.api_endpoints.len())
        } else {
            format!("API Endpoints ({})", orch.api_endpoints.len())
        };
        push_clamped_line(
            out,
            &format!("{ANSI_BOLD}{ANSI_CYAN}{}", truncate_chars(&ep_title, width)),
            width,
        );
        let model_word = if ru { "мод." } else { "models" };
        for ep in orch.api_endpoints.iter().take(ep_shown) {
            let (check, check_color) = if ep.enabled {
                ("[x]", ANSI_GREEN)
            } else {
                ("[ ]", ANSI_DIM)
            };
            let rest = format!(
                "{}  {}  ({} {model_word})",
                ep.name,
                ep.base_url,
                ep.discovered_models.len()
            );
            let avail = width.saturating_sub(6);
            let ep_row = format!(
                "  {check_color}{check}{ANSI_RESET} {}",
                truncate_chars(&rest, avail)
            );
            push_clamped_line(out, &ep_row, width);
        }
        if ep_more {
            let extra = orch.api_endpoints.len().saturating_sub(ep_shown);
            let more = if ru {
                format!("  +{extra} ещё")
            } else {
                format!("  +{extra} more")
            };
            push_clamped_line(out, &format!("{ANSI_DIM}{more}"), width);
        }
    }

    // Optional spacer line only when vertical budget has room
    if leftover_rows >= 1 {
        out.push_str("\r\n");
    }

    // Transient notice
    if let Some(ref msg) = state.notice {
        push_clamped_line(
            out,
            &format!("{ANSI_YELLOW}{}", truncate_chars(msg, width)),
            width,
        );
    }

    if state.show_help {
        let help_text = if ru {
            "Горячие клавиши: 1/2 вкладки · ↑/↓/j/k выбор · Space/Enter харнесс · m модель · o оркестратор · +/- или [/] паралл. · s скан · r обнов. · l EN/RU · Esc назад · q выход"
        } else {
            "Keys: 1/2 tabs · ↑/↓/j/k select · Space/Enter toggle harness · m model · o orchestrator · +/- or [/] parallel · s scan · r refresh · l EN/RU · Esc back · q quit"
        };
        push_clamped_line(
            out,
            &format!("{ANSI_DIM}{}", truncate_chars(help_text, width)),
            width,
        );
    }

    let bar = if ru {
        "1/2 вкладки  ↑/↓/j/k выбор  Space/Enter вкл  m модель  o оркестр.  +/- паралл.  s скан  r обнов.  l EN/RU  ? помощь  q выход"
    } else {
        "1/2 tabs  ↑/↓/j/k select  Space/Enter toggle  m model  o on/off  +/- parallel  s scan  r refresh  l EN/RU  ? help  q quit"
    };
    push_clamped_line(
        out,
        &format!("{ANSI_BOLD}{}", truncate_chars(bar, width)),
        width,
    );
}

/// Render a full TUI frame as an ANSI-styled string using `\r\n` line endings.
pub fn render_frame(state: &TuiState, cols: u16, rows: u16) -> String {
    let width = if cols > 0 { (cols as usize).max(1) } else { 80 };
    let ru = state.lang == UiLang::Ru;
    let mut out = String::with_capacity(4096);

    // Header + Tab bar
    let header_title = "Remote Harness MCP  ·  rhm";
    let lang_badge = format!("[{}]", state.lang.code());
    let gap = width
        .saturating_sub(header_title.chars().count() + lang_badge.chars().count())
        .max(2);
    let header_row = format!(
        "{ANSI_BOLD}{ANSI_CYAN}{header_title}{ANSI_RESET}{}{ANSI_DIM}{lang_badge}{ANSI_RESET}",
        " ".repeat(gap)
    );
    push_clamped_line(&mut out, &header_row, width);
    push_clamped_line(&mut out, &render_tab_bar(state), width);
    out.push_str(&format!("{ANSI_DIM}{}{ANSI_RESET}\r\n", "─".repeat(width)));

    if state.active_tab == TuiTab::Orchestrator {
        render_orchestrator_tab(&mut out, state, width, rows);
        return clamp_frame(&out, cols, rows);
    }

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
            "Горячие клавиши: 1/2 вкладки · Tab/←/→ режим · d папка · i/I изоляция · c удалённый контроль · o оркестратор · p пауза · r обновить · l EN/RU · q выход"
        } else {
            "Keys: 1/2 tabs · Tab/Left/Right mode · d edit home · i strict / I net isolation · c remote control · o orchestrator · p pause · r refresh · l EN/RU · q quit"
        };
        out.push_str(&format!("{ANSI_DIM}{help_text}{ANSI_RESET}\r\n"));
    }

    // Hotkey bar
    let bar = if ru {
        "1/2 вкладки   q выход   ? помощь   p пауза   d папка   i/I изоляция   c контроль   o оркестратор   r обновить   l EN/RU"
    } else {
        "1/2 tabs   q quit   ? help   p pause   d home   i/I isolation   c remote   o orchestrator   r refresh   l EN/RU"
    };
    out.push_str(&format!("{ANSI_BOLD}{bar}{ANSI_RESET}\r\n"));

    clamp_frame(&out, cols, rows)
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
    let frame = clamp_frame(&render_frame(state, cols, rows), cols, rows);
    let mut stdout = io::stdout();
    execute!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
    stdout.write_all(frame.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Asynchronous background results sent back to the TUI event loop.
enum BgResult {
    Health(NodeSnapshot),
    OrchestratorSnapshot(OrchestratorSnapshot),
    OrchestratorMutation {
        res: Result<Value>,
        snapshot: Option<OrchestratorSnapshot>,
        health: Option<NodeSnapshot>,
    },
}

fn spawn_health_poll(client: Client, target: ControlTarget, tx: mpsc::UnboundedSender<BgResult>) {
    tokio::spawn(async move {
        let snap = poll_health(&client, &target).await;
        let _ = tx.send(BgResult::Health(snap));
    });
}

fn spawn_orchestrator_fetch(target: ControlTarget, tx: mpsc::UnboundedSender<BgResult>) {
    tokio::spawn(async move {
        let snap = fetch_orchestrator_snapshot(&target).await;
        let _ = tx.send(BgResult::OrchestratorSnapshot(snap));
    });
}

fn spawn_orchestrator_mutation(
    client: Client,
    target: ControlTarget,
    args: Value,
    fallback_args: Option<Value>,
    fetch_after_if_missing: bool,
    tx: mpsc::UnboundedSender<BgResult>,
) {
    tokio::spawn(async move {
        let primary = call_node_control(&target, args).await;
        let res = match (primary, fallback_args) {
            (Ok(val), _) => Ok(val),
            (Err(err), Some(fb)) if err.to_string().contains("unknown orchestrator op") => {
                call_node_control(&target, fb).await
            }
            (Err(err), _) => Err(err),
        };
        match res {
            Ok(val) => {
                let snapshot =
                    if val.get("snapshot").is_some() || val.get("cli_harnesses").is_some() {
                        Some(OrchestratorSnapshot::from_json(&val))
                    } else if fetch_after_if_missing {
                        Some(fetch_orchestrator_snapshot(&target).await)
                    } else {
                        None
                    };
                let health = Some(poll_health(&client, &target).await);
                let _ = tx.send(BgResult::OrchestratorMutation {
                    res: Ok(val),
                    snapshot,
                    health,
                });
            }
            Err(err) => {
                let _ = tx.send(BgResult::OrchestratorMutation {
                    res: Err(err),
                    snapshot: None,
                    health: None,
                });
            }
        }
    });
}

/// Launch the interactive console TUI attached to the running local node.
///
/// Never binds a listening port; polls `GET /health` every 1s (and Orchestrator
/// state every 3s while on Tab 2) and sends live control switches via
/// `POST /local/control`.
pub async fn run_tui(target: &ControlTarget) -> Result<()> {
    let client = Client::builder().timeout(Duration::from_secs(2)).build()?;
    let mut state = TuiState::new(target.clone());
    let mut guard = TerminalGuard::enter()?;

    let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgResult>();

    let initial = poll_health(&client, target).await;
    state.apply_snapshot(initial);
    draw(&state)?;

    let mut last_poll = Instant::now();
    let mut last_orch_poll = Instant::now();
    let mut health_poll_in_flight = false;
    let mut orch_poll_in_flight = false;

    loop {
        let mut needs_redraw = false;

        while let Ok(msg) = bg_rx.try_recv() {
            match msg {
                BgResult::Health(snap) => {
                    health_poll_in_flight = false;
                    state.apply_snapshot(snap);
                    needs_redraw = true;
                }
                BgResult::OrchestratorSnapshot(snap) => {
                    orch_poll_in_flight = false;
                    if matches!(state.orch_pending, Some(OrchPendingOp::Loading)) {
                        state.orch_pending = None;
                    }
                    state.apply_orchestrator_snapshot(snap);
                    last_orch_poll = Instant::now();
                    needs_redraw = true;
                }
                BgResult::OrchestratorMutation {
                    res,
                    snapshot,
                    health,
                } => {
                    orch_poll_in_flight = false;
                    state.orch_pending = None;
                    match res {
                        Ok(val) => {
                            state.notice = val
                                .get("message")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string);
                        }
                        Err(err) => {
                            state.notice = Some(format!("Error: {err}"));
                        }
                    }
                    if let Some(snap) = snapshot {
                        state.apply_orchestrator_snapshot(snap);
                    }
                    if let Some(h) = health {
                        state.apply_snapshot(h);
                    }
                    last_orch_poll = Instant::now();
                    needs_redraw = true;
                }
            }
        }

        if last_poll.elapsed() >= POLL_INTERVAL && !health_poll_in_flight {
            health_poll_in_flight = true;
            last_poll = Instant::now();
            spawn_health_poll(client.clone(), target.clone(), bg_tx.clone());
        }

        if state.active_tab == TuiTab::Orchestrator
            && state.snapshot.online
            && !orch_poll_in_flight
            && state.orch_pending.is_none()
            && last_orch_poll.elapsed() >= ORCH_POLL_INTERVAL
        {
            orch_poll_in_flight = true;
            if !state.orchestrator.loaded {
                state.orch_pending = Some(OrchPendingOp::Loading);
                needs_redraw = true;
            }
            last_orch_poll = Instant::now();
            spawn_orchestrator_fetch(target.clone(), bg_tx.clone());
        }

        if needs_redraw {
            draw(&state)?;
        }

        if event::poll(EVENT_POLL_STEP)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(
                        &client,
                        &mut state,
                        key,
                        &mut last_orch_poll,
                        &mut orch_poll_in_flight,
                        &bg_tx,
                    )
                    .await?
                    {
                        break;
                    }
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
async fn handle_key(
    client: &Client,
    state: &mut TuiState,
    key: KeyEvent,
    last_orch_poll: &mut Instant,
    orch_poll_in_flight: &mut bool,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) -> Result<bool> {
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
        KeyCode::Esc => return Ok(state.handle_escape()),
        KeyCode::Tab | KeyCode::Left | KeyCode::Right if state.active_tab == TuiTab::Dashboard => {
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
        KeyCode::Up if state.active_tab == TuiTab::Orchestrator => {
            state.select_prev_harness();
        }
        KeyCode::Down if state.active_tab == TuiTab::Orchestrator => {
            state.select_next_harness();
        }
        KeyCode::Enter if state.active_tab == TuiTab::Orchestrator => {
            if state.snapshot.online && state.orchestrator.loaded {
                spawn_toggle_selected_harness(client, state, orch_poll_in_flight, bg_tx);
                *last_orch_poll = Instant::now();
            }
        }
        KeyCode::Char(raw) => match normalize_hotkey(raw) {
            'q' | 'Q' => return Ok(true),
            '1' => {
                state.active_tab = TuiTab::Dashboard;
            }
            '2' => {
                state.active_tab = TuiTab::Orchestrator;
                if state.snapshot.online && !*orch_poll_in_flight && state.orch_pending.is_none() {
                    *orch_poll_in_flight = true;
                    state.orch_pending = Some(OrchPendingOp::Loading);
                    *last_orch_poll = Instant::now();
                    spawn_orchestrator_fetch(state.target.clone(), bg_tx.clone());
                }
            }
            '?' => {
                state.show_help = !state.show_help;
            }
            'l' | 'L' => {
                state.lang = state.lang.toggle();
                state.lang_overridden = true;
            }
            'r' | 'R' => {
                spawn_health_poll(client.clone(), state.target.clone(), bg_tx.clone());
                if state.active_tab == TuiTab::Orchestrator
                    && state.snapshot.online
                    && !*orch_poll_in_flight
                {
                    *orch_poll_in_flight = true;
                    state.orch_pending = Some(OrchPendingOp::Loading);
                    *last_orch_poll = Instant::now();
                    spawn_orchestrator_fetch(state.target.clone(), bg_tx.clone());
                }
                state.notice = Some(if state.lang == UiLang::Ru {
                    "Обновление…".to_string()
                } else {
                    "Refreshing…".to_string()
                });
            }
            'o' | 'O' if state.snapshot.online => {
                let current =
                    if state.active_tab == TuiTab::Orchestrator && state.orchestrator.loaded {
                        state.orchestrator.enabled
                    } else {
                        state.snapshot.orchestrator_enabled
                    };
                state.orch_pending = Some(OrchPendingOp::Updating);
                *orch_poll_in_flight = true;
                *last_orch_poll = Instant::now();
                spawn_orchestrator_mutation(
                    client.clone(),
                    state.target.clone(),
                    json!({
                        "action": "orchestrator",
                        "op": "set_enabled",
                        "enabled": !current
                    }),
                    None,
                    state.active_tab == TuiTab::Orchestrator,
                    bg_tx.clone(),
                );
            }
            // Tab 1 (Dashboard) hotkeys
            'p' | 'P' if state.active_tab == TuiTab::Dashboard => {
                if state.snapshot.online {
                    let action = if state.snapshot.paused {
                        "resume"
                    } else {
                        "pause"
                    };
                    apply_control(client, state, json!({ "action": action })).await;
                }
            }
            'd' | 'D' if state.active_tab == TuiTab::Dashboard => {
                if state.snapshot.online {
                    state.editing_home = true;
                    state.home_input = state.snapshot.workspace.clone();
                    state.notice = None;
                }
            }
            'i' if state.active_tab == TuiTab::Dashboard => {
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
            'I' if state.active_tab == TuiTab::Dashboard => {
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
            'c' | 'C' if state.active_tab == TuiTab::Dashboard && state.snapshot.online => {
                let next = !state.snapshot.remote_control;
                apply_control(
                    client,
                    state,
                    json!({ "action": "remote_control", "enabled": next }),
                )
                .await;
            }
            // Tab 2 (Orchestrator) hotkeys
            'j' | 'J' if state.active_tab == TuiTab::Orchestrator => {
                state.select_next_harness();
            }
            'k' | 'K' if state.active_tab == TuiTab::Orchestrator => {
                state.select_prev_harness();
            }
            ' ' if state.active_tab == TuiTab::Orchestrator
                && state.snapshot.online
                && state.orchestrator.loaded =>
            {
                spawn_toggle_selected_harness(client, state, orch_poll_in_flight, bg_tx);
                *last_orch_poll = Instant::now();
            }
            'm' | 'M'
                if state.active_tab == TuiTab::Orchestrator
                    && state.snapshot.online
                    && state.orchestrator.loaded =>
            {
                spawn_cycle_selected_harness_model(client, state, orch_poll_in_flight, bg_tx);
                *last_orch_poll = Instant::now();
            }
            '+' | '=' | ']'
                if state.active_tab == TuiTab::Orchestrator
                    && state.snapshot.online
                    && state.orchestrator.loaded =>
            {
                let next = state
                    .orchestrator
                    .max_parallel_runs
                    .saturating_add(1)
                    .clamp(MAX_PARALLEL_MIN, MAX_PARALLEL_MAX);
                spawn_orchestrator_max_parallel(client, state, next, orch_poll_in_flight, bg_tx);
                *last_orch_poll = Instant::now();
            }
            '-' | '_' | '['
                if state.active_tab == TuiTab::Orchestrator
                    && state.snapshot.online
                    && state.orchestrator.loaded =>
            {
                let next = state
                    .orchestrator
                    .max_parallel_runs
                    .saturating_sub(1)
                    .clamp(MAX_PARALLEL_MIN, MAX_PARALLEL_MAX);
                spawn_orchestrator_max_parallel(client, state, next, orch_poll_in_flight, bg_tx);
                *last_orch_poll = Instant::now();
            }
            's' | 'S' if state.active_tab == TuiTab::Orchestrator && state.snapshot.online => {
                state.orch_pending = Some(OrchPendingOp::Scanning);
                *orch_poll_in_flight = true;
                state.notice = Some(if state.lang == UiLang::Ru {
                    "Сканирование…".to_string()
                } else {
                    "Scanning…".to_string()
                });
                *last_orch_poll = Instant::now();
                spawn_orchestrator_mutation(
                    client.clone(),
                    state.target.clone(),
                    json!({ "action": "orchestrator", "op": "scan" }),
                    None,
                    true,
                    bg_tx.clone(),
                );
            }
            _ => {}
        },
        _ => {}
    }

    Ok(false)
}

async fn fetch_orchestrator_snapshot(target: &ControlTarget) -> OrchestratorSnapshot {
    let primary = call_node_control(target, json!({ "action": "orchestrator", "op": "get" })).await;
    match primary {
        Ok(val) => OrchestratorSnapshot::from_json(&val),
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("unknown orchestrator op") {
                match call_node_control(target, json!({ "action": "orchestrator", "op": "list" }))
                    .await
                {
                    Ok(val) => OrchestratorSnapshot::from_json(&val),
                    Err(fallback_err) => OrchestratorSnapshot::with_error(fallback_err.to_string()),
                }
            } else {
                OrchestratorSnapshot::with_error(msg)
            }
        }
    }
}

fn spawn_orchestrator_max_parallel(
    client: &Client,
    state: &mut TuiState,
    next: usize,
    orch_poll_in_flight: &mut bool,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let clamped = next.clamp(MAX_PARALLEL_MIN, MAX_PARALLEL_MAX);
    state.orch_pending = Some(OrchPendingOp::Updating);
    *orch_poll_in_flight = true;
    spawn_orchestrator_mutation(
        client.clone(),
        state.target.clone(),
        json!({
            "action": "orchestrator",
            "op": "update_settings",
            "max_parallel_runs": clamped
        }),
        Some(json!({
            "action": "orchestrator",
            "op": "set_settings",
            "max_parallel_runs": clamped
        })),
        true,
        bg_tx.clone(),
    );
}

fn spawn_toggle_selected_harness(
    client: &Client,
    state: &mut TuiState,
    orch_poll_in_flight: &mut bool,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let Some(harness) = state
        .orchestrator
        .cli_harnesses
        .get(state.selected_harness)
        .cloned()
    else {
        return;
    };
    let next_enabled = !harness.enabled;
    state.orch_pending = Some(OrchPendingOp::Updating);
    *orch_poll_in_flight = true;
    spawn_orchestrator_mutation(
        client.clone(),
        state.target.clone(),
        json!({
            "action": "orchestrator",
            "op": "update_harness",
            "id": harness.id,
            "enabled": next_enabled
        }),
        None,
        true,
        bg_tx.clone(),
    );
}

fn spawn_cycle_selected_harness_model(
    client: &Client,
    state: &mut TuiState,
    orch_poll_in_flight: &mut bool,
    bg_tx: &mpsc::UnboundedSender<BgResult>,
) {
    let Some(harness) = state
        .orchestrator
        .cli_harnesses
        .get(state.selected_harness)
        .cloned()
    else {
        return;
    };
    let Some(next_model) = harness.next_default_model() else {
        return;
    };
    state.orch_pending = Some(OrchPendingOp::Updating);
    *orch_poll_in_flight = true;
    state.notice = Some(if state.lang == UiLang::Ru {
        format!("Модель: {next_model}…")
    } else {
        format!("Model: {next_model}…")
    });
    spawn_orchestrator_mutation(
        client.clone(),
        state.target.clone(),
        json!({
            "action": "orchestrator",
            "op": "update_harness",
            "id": harness.id,
            "default_model": next_model
        }),
        None,
        true,
        bg_tx.clone(),
    );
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
        assert_eq!(normalize_hotkey('ы'), 's');
        assert_eq!(normalize_hotkey('Ы'), 'S');
        assert_eq!(normalize_hotkey('о'), 'j');
        assert_eq!(normalize_hotkey('О'), 'J');
        assert_eq!(normalize_hotkey('л'), 'k');
        assert_eq!(normalize_hotkey('Л'), 'K');
        assert_eq!(normalize_hotkey('х'), '[');
        assert_eq!(normalize_hotkey('ъ'), ']');
        assert_eq!(normalize_hotkey('ь'), 'm');
        assert_eq!(normalize_hotkey('Ь'), 'M');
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

    fn sample_orchestrator_get_json() -> Value {
        json!({
            "schema_version": 1,
            "enabled": true,
            "max_parallel_runs": 4,
            "default_timeout_sec": 600,
            "state_revision": 9,
            "cli_harnesses": [
                {
                    "id": "opencode",
                    "name": "OpenCode",
                    "enabled": true,
                    "detected": true,
                    "command": "/usr/local/bin/opencode",
                    "version": "1.2.10",
                    "providers": ["anthropic", "openai", "google"],
                    "discovered_models": [
                        "claude-sonnet-4-5",
                        "claude-opus-4-1",
                        "gpt-5",
                        "gpt-5-mini",
                        "gemini-2.5-pro",
                        "gemini-2.5-flash",
                        "o3-mini",
                        "deepseek-r1"
                    ],
                    "default_model": "claude-sonnet-4-5"
                },
                {
                    "id": "codex",
                    "name": "Codex CLI",
                    "enabled": false,
                    "detected": false,
                    "command": "codex",
                    "version": null,
                    "providers": [],
                    "discovered_models": [],
                    "default_model": null
                }
            ],
            "api_endpoints": [
                {
                    "id": "openrouter",
                    "name": "OpenRouter",
                    "base_url": "https://openrouter.ai/api/v1",
                    "enabled": true,
                    "discovered_models": ["openai/gpt-5", "anthropic/claude-sonnet-4.5"],
                    "default_model": "openai/gpt-5"
                }
            ]
        })
    }

    #[test]
    fn orchestrator_get_json_parses_harnesses_endpoints_and_settings() {
        let flat = OrchestratorSnapshot::from_json(&sample_orchestrator_get_json());
        assert!(flat.loaded);
        assert!(flat.enabled);
        assert_eq!(flat.max_parallel_runs, 4);
        assert_eq!(flat.default_timeout_sec, 600);
        assert_eq!(flat.state_revision, 9);
        assert_eq!(flat.cli_harnesses.len(), 2);
        assert_eq!(flat.cli_harnesses[0].id, "opencode");
        assert!(flat.cli_harnesses[0].enabled);
        assert!(flat.cli_harnesses[0].detected);
        assert_eq!(flat.cli_harnesses[0].command, "/usr/local/bin/opencode");
        assert_eq!(flat.cli_harnesses[0].version.as_deref(), Some("1.2.10"));
        assert_eq!(
            flat.cli_harnesses[0].providers,
            vec!["anthropic", "openai", "google"]
        );
        assert_eq!(flat.cli_harnesses[0].discovered_models.len(), 8);
        assert_eq!(
            flat.cli_harnesses[0].default_model.as_deref(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(flat.cli_harnesses[1].id, "codex");
        assert!(!flat.cli_harnesses[1].detected);
        assert_eq!(flat.api_endpoints.len(), 1);
        assert_eq!(flat.api_endpoints[0].name, "OpenRouter");
        assert_eq!(
            flat.api_endpoints[0].base_url,
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(flat.api_endpoints[0].discovered_models.len(), 2);

        // Also supports mutation responses wrapping the snapshot in `"snapshot"`.
        let wrapped = OrchestratorSnapshot::from_json(&json!({
            "message": "Scanned",
            "snapshot": {
                "enabled": false,
                "max_parallel_runs": 99,
                "state_revision": 12,
                "cli_harnesses": [],
                "api_endpoints": []
            }
        }));
        assert!(wrapped.loaded);
        assert!(!wrapped.enabled);
        assert_eq!(wrapped.max_parallel_runs, MAX_PARALLEL_MAX);
        assert_eq!(wrapped.state_revision, 12);
    }

    #[test]
    fn render_frame_orchestrator_tab_en_and_ru_shows_harnesses_providers_models_and_selection() {
        let mut state = sample_online_state(UiLang::En);
        state.active_tab = TuiTab::Orchestrator;
        state.snapshot.orchestrator_enabled = true;
        state.snapshot.orchestrator_running = 2;
        state.apply_orchestrator_snapshot(OrchestratorSnapshot::from_json(
            &sample_orchestrator_get_json(),
        ));

        let frame_en = render_frame(&state, 120, 38);
        assert!(frame_en.contains("[1] Dashboard"));
        assert!(frame_en.contains("[2] Orchestrator"));
        assert!(frame_en.contains("Max parallel:"));
        assert!(frame_en.contains("4"));
        assert!(frame_en.contains("CLI Harnesses (1 detected / 2 total)"));
        assert!(frame_en.contains(">\x1b[0m \x1b[32m[x]\x1b[0m"));
        assert!(frame_en.contains("opencode"));
        assert!(frame_en.contains("DETECTED 1.2.10"));
        assert!(frame_en.contains("anthropic, openai, google"));
        assert!(frame_en.contains("all (8) · claude-sonnet-4-5"));
        assert!(frame_en.contains("codex"));
        assert!(frame_en.contains("not found"));
        assert!(frame_en.contains("/usr/local/bin/opencode"));
        assert!(frame_en.contains("+2 more"));
        assert!(frame_en.contains("API Endpoints (1)"));
        assert!(frame_en.contains("OpenRouter"));
        assert!(frame_en.contains("https://openrouter.ai/api/v1"));

        // Move selection cursor to second harness (`codex`)
        state.select_next_harness();
        assert_eq!(state.selected_harness, 1);
        let frame_en_sel2 = render_frame(&state, 120, 38);
        assert!(frame_en_sel2.contains("Selected:\x1b[0m \x1b[1mcodex (Codex CLI)\x1b[0m"));

        // Render in Russian at 120x38
        state.select_prev_harness();
        state.lang = UiLang::Ru;
        let frame_ru = render_frame(&state, 120, 38);
        assert!(frame_ru.contains("[1] Дашборд"));
        assert!(frame_ru.contains("[2] Оркестратор"));
        assert!(frame_ru.contains("Макс. параллельно:"));
        assert!(frame_ru.contains("CLI-харнессы (1 найдено / 2 всего)"));
        assert!(frame_ru.contains("НАЙДЕН 1.2.10"));
        assert!(frame_ru.contains("не найден"));
        assert!(frame_ru.contains("все (8) · claude-sonnet-4-5"));
        assert!(frame_ru.contains("+2 ещё"));
        assert!(frame_ru.contains("API-эндпоинты (1)"));

        // Compact / narrow terminals must render cleanly without panicking
        let narrow_en = render_frame(&state, 52, 18);
        assert!(narrow_en.contains("opencode"));
        state.lang = UiLang::En;
        let tiny_en = render_frame(&state, 40, 16);
        assert!(tiny_en.contains("opencode"));
    }

    #[test]
    fn render_frame_orchestrator_tab_80x24_clamps_rows_and_cols() {
        let mut state = sample_online_state(UiLang::En);
        state.active_tab = TuiTab::Orchestrator;
        state.show_help = true;
        state.orch_pending = Some(OrchPendingOp::Scanning);
        state.notice = Some("Scanning all local CLI harnesses for available models...".to_string());

        let harnesses: Vec<Value> = (0..10)
            .map(|idx| {
                json!({
                    "id": format!("harness-{idx:02}"),
                    "name": format!("Long Harness Name #{idx}"),
                    "enabled": idx % 2 == 0,
                    "detected": true,
                    "command": format!("/usr/local/bin/very-long-harness-binary-{idx}"),
                    "version": "2.4.11-beta.1",
                    "providers": ["anthropic", "openai", "google", "openrouter"],
                    "discovered_models": [
                        "claude-sonnet-4-5",
                        "gpt-5-codex",
                        "gemini-2.5-pro",
                        "deepseek-r1-0528"
                    ],
                    "allowed_models": if idx % 2 == 0 {
                        json!(["claude-sonnet-4-5", "gpt-5-codex"])
                    } else {
                        json!([])
                    },
                    "default_model": "claude-sonnet-4-5"
                })
            })
            .collect();
        let endpoints: Vec<Value> = (0..3)
            .map(|idx| {
                json!({
                    "id": format!("ep-{idx}"),
                    "name": format!("Endpoint {idx}"),
                    "base_url": format!("https://api-{idx}.example.com/v1/openai"),
                    "enabled": true,
                    "discovered_models": ["model-a", "model-b"]
                })
            })
            .collect();

        state.apply_orchestrator_snapshot(OrchestratorSnapshot::from_json(&json!({
            "enabled": true,
            "max_parallel_runs": 5,
            "cli_harnesses": harnesses,
            "api_endpoints": endpoints
        })));

        for (lang, expected_tab, expected_busy) in [
            (UiLang::En, "[2] Orchestrator", "Scanning…"),
            (UiLang::Ru, "[2] Оркестратор", "Сканирование…"),
        ] {
            state.lang = lang;
            let frame = render_frame(&state, 80, 24);
            let lines: Vec<&str> = frame.split("\r\n").collect();
            assert!(
                lines.len() <= 24,
                "80x24 frame must have <= 24 lines, got {}",
                lines.len()
            );
            assert!(
                lines[0].contains("Remote Harness MCP  ·  rhm"),
                "top header must stay on row 0"
            );
            assert!(
                lines[1].contains(expected_tab),
                "tab bar must stay on row 1"
            );
            assert!(frame.contains(expected_busy));
            for (i, line) in lines.iter().enumerate() {
                let vis = visible_char_count(line);
                assert!(
                    vis <= 80,
                    "line {i} exceeded 80 visible chars ({vis}): {line:?}"
                );
            }
        }

        // Narrow terminal (rem < 18) must also never exceed width or height.
        state.lang = UiLang::En;
        let narrow = render_frame(&state, 52, 20);
        let narrow_lines: Vec<&str> = narrow.split("\r\n").collect();
        assert!(narrow_lines.len() <= 20);
        for (i, line) in narrow_lines.iter().enumerate() {
            let vis = visible_char_count(line);
            assert!(
                vis <= 52,
                "narrow line {i} exceeded 52 visible chars ({vis}): {line:?}"
            );
        }
    }

    #[test]
    fn orchestrator_allowed_models_parsing_and_model_cycling() {
        let snap = OrchestratorSnapshot::from_json(&json!({
            "enabled": true,
            "max_parallel_runs": 4,
            "cli_harnesses": [
                {
                    "id": "claude",
                    "name": "Claude Code",
                    "enabled": true,
                    "detected": true,
                    "command": "claude",
                    "providers": ["anthropic"],
                    "discovered_models": [
                        "claude-sonnet-4-5",
                        "claude-opus-4-1",
                        "claude-haiku-3-5",
                        "gpt-5"
                    ],
                    "allowed_models": ["claude-sonnet-4-5", "claude-opus-4-1"],
                    "default_model": "claude-sonnet-4-5"
                },
                {
                    "id": "opencode",
                    "name": "OpenCode",
                    "enabled": true,
                    "detected": true,
                    "command": "opencode",
                    "providers": ["openai"],
                    "discovered_models": ["gpt-5", "o3-mini"],
                    "allowed_models": [],
                    "default_model": "o3-mini"
                }
            ],
            "api_endpoints": []
        }));

        assert_eq!(snap.cli_harnesses.len(), 2);
        let h0 = &snap.cli_harnesses[0];
        assert_eq!(
            h0.allowed_models,
            vec!["claude-sonnet-4-5", "claude-opus-4-1"]
        );
        assert_eq!(
            format_harness_model_summary(h0, false),
            "2/4 · claude-sonnet-4-5"
        );
        assert_eq!(h0.next_default_model().as_deref(), Some("claude-opus-4-1"));

        let h1 = &snap.cli_harnesses[1];
        assert!(h1.allowed_models.is_empty());
        assert_eq!(format_harness_model_summary(h1, false), "all (2) · o3-mini");
        assert_eq!(format_harness_model_summary(h1, true), "все (2) · o3-mini");
        // Cycling from last model wraps around to first discovered model.
        assert_eq!(h1.next_default_model().as_deref(), Some("gpt-5"));
    }

    #[test]
    fn escape_navigation_closes_help_switches_tabs_and_quits_only_on_dashboard() {
        let mut state = sample_online_state(UiLang::En);
        state.active_tab = TuiTab::Orchestrator;
        state.show_help = true;

        // 1) Help open on Tab 2 -> closes help, stays on Tab 2, does not quit
        assert!(!state.handle_escape());
        assert!(!state.show_help);
        assert_eq!(state.active_tab, TuiTab::Orchestrator);

        // 2) Help closed on Tab 2 -> switches back to Tab 1 (Dashboard), does not quit
        assert!(!state.handle_escape());
        assert_eq!(state.active_tab, TuiTab::Dashboard);

        // 3) Help open on Tab 1 -> closes help, stays on Tab 1, does not quit
        state.show_help = true;
        assert!(!state.handle_escape());
        assert!(!state.show_help);
        assert_eq!(state.active_tab, TuiTab::Dashboard);

        // 4) Help closed on Tab 1 -> quits
        assert!(state.handle_escape());
    }
}
