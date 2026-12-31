//! Visual GUI Agent (`gui_agent`): Planner + Fast Local/API Grounding Actor.
//!
//! Provides:
//! - Persistent configuration (`gui_agent.json` in the RHM config directory) for
//!   either a managed local Hugging Face GGUF VLM (`llama-server`, zero Python)
//!   or an OpenAI-compatible Vision API endpoint.
//! - Curated Hugging Face GUI-grounding model catalog with live hardware fit
//!   estimation (RAM / free disk / recommended compute backend).
//! - Managed Hugging Face downloader (with HTTP `Range` resume & progress state)
//!   and on-demand `llama-server` lifecycle management with idle unload.
//! - Conditional MCP tool `gui_agent` (only exposed in `tools/list` when enabled
//!   and configured) running a tight local capture -> ground/act -> diff-wait
//!   loop with physical mouse-move kill-switch and destructive-action pauses.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sysinfo::{Disks, System};

use crate::desktop_input;
use crate::media;
use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_LLAMA_PORT: u16 = 18099;
pub const DEFAULT_IDLE_UNLOAD_SEC: u64 = 180;
pub const DEFAULT_CONTEXT_SIZE: u32 = 4096;
pub const MAX_CONTEXT_SIZE: u32 = 8192;
pub const MIN_COMMIT_HEADROOM_GB: f64 = 1.5;
pub const MIN_SYSTEM_DRIVE_FREE_GB: f64 = 2.0;
pub const MIN_DOWNLOAD_HEADROOM_GB: f64 = 2.0;
pub const DEFAULT_MAX_STEPS: u32 = 12;
pub const MAX_STEPS_CAP: u32 = 30;
pub const MAX_PLANNED_BATCH_STEPS: usize = 16;

// ---------------------------------------------------------------------------
// Configuration & Sanitized Snapshot
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GuiAgentBackend {
    #[default]
    FastNative,
    LocalHf,
    Api,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalHfConfig {
    #[serde(default)]
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub repo_id: String,
    #[serde(default)]
    pub gguf_file: String,
    #[serde(default)]
    pub mmproj_file: Option<String>,
    #[serde(default = "default_llama_port")]
    pub llama_port: u16,
    #[serde(default = "default_gpu_layers")]
    pub gpu_layers: i32,
    #[serde(default = "default_idle_unload_sec")]
    pub idle_unload_sec: u64,
    #[serde(default)]
    pub storage_dir: Option<String>,
    #[serde(default = "default_context_size")]
    pub context_size: u32,
    #[serde(default)]
    pub no_mmproj_offload: bool,
}

fn default_llama_port() -> u16 {
    DEFAULT_LLAMA_PORT
}
fn default_gpu_layers() -> i32 {
    99
}
fn default_idle_unload_sec() -> u64 {
    DEFAULT_IDLE_UNLOAD_SEC
}
fn default_context_size() -> u32 {
    DEFAULT_CONTEXT_SIZE
}

impl Default for LocalHfConfig {
    fn default() -> Self {
        Self {
            catalog_id: None,
            repo_id: String::new(),
            gguf_file: String::new(),
            mmproj_file: None,
            llama_port: DEFAULT_LLAMA_PORT,
            gpu_layers: 99,
            idle_unload_sec: DEFAULT_IDLE_UNLOAD_SEC,
            storage_dir: None,
            context_size: DEFAULT_CONTEXT_SIZE,
            no_mmproj_offload: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApiTransportMode {
    #[default]
    Auto,
    LiveGemini,
    LiveOpenAi,
    ScreenshotHttp,
}

impl ApiTransportMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "live_gemini" | "gemini_live" | "gemini_bidi" => Ok(Self::LiveGemini),
            "live_openai" | "openai_realtime" | "gpt_live" | "gpt_realtime" => Ok(Self::LiveOpenAi),
            "screenshot_http" | "http" | "batch_http" | "screenshots" => Ok(Self::ScreenshotHttp),
            other => Err(format!("unknown transport_mode '{other}'")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ApiBackendConfig {
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub transport_mode: ApiTransportMode,
    #[serde(default)]
    pub orchestrator_endpoint_id: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
}

impl ApiBackendConfig {
    pub fn effective_protocol(&self) -> &'static str {
        match self.transport_mode {
            ApiTransportMode::LiveGemini => "gemini_bidi",
            ApiTransportMode::LiveOpenAi => "openai_realtime",
            ApiTransportMode::ScreenshotHttp => "screenshot_http",
            ApiTransportMode::Auto => {
                if crate::gui_live_ws::is_live_stream_model(&self.model) {
                    match crate::gui_live_ws::detect_live_protocol(&self.model, &self.base_url) {
                        crate::gui_live_ws::LiveProtocol::GeminiBidi => "gemini_bidi",
                        crate::gui_live_ws::LiveProtocol::OpenAiRealtime => "openai_realtime",
                    }
                } else {
                    "screenshot_http"
                }
            }
        }
    }

    pub fn uses_live_stream(&self) -> bool {
        matches!(self.effective_protocol(), "gemini_bidi" | "openai_realtime")
    }
    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }

    pub fn api_key_hint(&self) -> Option<String> {
        let key = self.api_key.as_deref()?.trim();
        if key.is_empty() {
            return None;
        }
        let chars: Vec<char> = key.chars().collect();
        if chars.len() <= 8 {
            return Some("****".to_string());
        }
        let prefix: String = chars.iter().take(3).collect();
        let suffix: String = chars.iter().skip(chars.len() - 4).collect();
        Some(format!("{prefix}...{suffix}"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuiAgentConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub backend: GuiAgentBackend,
    #[serde(default)]
    pub local: LocalHfConfig,
    #[serde(default)]
    pub api: ApiBackendConfig,
    #[serde(default = "default_max_steps")]
    pub default_max_steps: u32,
    #[serde(default = "default_true")]
    pub confirm_destructive: bool,
    #[serde(default = "default_true")]
    pub kill_switch_enabled: bool,
    #[serde(default = "default_true")]
    pub hud_annotations_enabled: bool,
}

fn default_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}
fn default_max_steps() -> u32 {
    DEFAULT_MAX_STEPS
}
fn default_true() -> bool {
    true
}

impl Default for GuiAgentConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            enabled: false,
            backend: GuiAgentBackend::FastNative,
            local: LocalHfConfig::default(),
            api: ApiBackendConfig::default(),
            default_max_steps: DEFAULT_MAX_STEPS,
            confirm_destructive: true,
            kill_switch_enabled: true,
            hud_annotations_enabled: true,
        }
    }
}

impl GuiAgentConfig {
    pub fn normalize(&mut self) {
        if self.schema_version == 0 {
            self.schema_version = CONFIG_SCHEMA_VERSION;
        }
        if self.local.llama_port == 0 {
            self.local.llama_port = DEFAULT_LLAMA_PORT;
        }
        if self.local.context_size == 0 {
            self.local.context_size = DEFAULT_CONTEXT_SIZE;
        } else {
            self.local.context_size = self.local.context_size.clamp(1024, MAX_CONTEXT_SIZE);
        }
        self.default_max_steps = self.default_max_steps.clamp(1, MAX_STEPS_CAP);
        self.api.base_url = self.api.base_url.trim().trim_end_matches('/').to_string();
        self.api.model = self.api.model.trim().to_string();
        self.local.repo_id = self.local.repo_id.trim().to_string();
        self.local.gguf_file = self.local.gguf_file.trim().to_string();
        if let Some(ref mut mm) = self.local.mmproj_file {
            let trimmed = mm.trim().to_string();
            if trimmed.is_empty() {
                self.local.mmproj_file = None;
            } else {
                *mm = trimmed;
            }
        }
        if let Some(ref mut dir) = self.local.storage_dir {
            let trimmed = dir.trim().to_string();
            if trimmed.is_empty() {
                self.local.storage_dir = None;
            } else {
                *dir = trimmed;
            }
        }
    }

    pub fn is_configured(&self) -> bool {
        match self.backend {
            GuiAgentBackend::FastNative => true,
            GuiAgentBackend::Api => {
                !self.api.base_url.trim().is_empty() && !self.api.model.trim().is_empty()
            }
            GuiAgentBackend::LocalHf => {
                !self.local.repo_id.trim().is_empty() && !self.local.gguf_file.trim().is_empty()
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.enabled && self.is_configured()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SanitizedApiBackend {
    pub base_url: String,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub model: String,
    pub transport_mode: ApiTransportMode,
    pub detected_protocol: String,
    pub orchestrator_endpoint_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveHealthSnapshot {
    pub verified: bool,
    pub fallback_active: bool,
    pub consecutive_failures: u32,
    pub failure_threshold: u32,
    pub last_error_code: Option<String>,
    pub last_error: Option<String>,
    pub last_checked_unix_sec: Option<u64>,
    pub checked_model: Option<String>,
    pub checked_base_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuiAgentSnapshot {
    pub schema_version: u32,
    pub enabled: bool,
    pub configured: bool,
    pub active: bool,
    pub live_tool_active: bool,
    pub backend: GuiAgentBackend,
    pub local: LocalHfConfig,
    pub api: SanitizedApiBackend,
    pub live_health: LiveHealthSnapshot,
    pub default_max_steps: u32,
    pub confirm_destructive: bool,
    pub kill_switch_enabled: bool,
    pub hardware: HardwareProfile,
    pub runtime: RuntimeStatusSnapshot,
    pub state_revision: u64,
}

// ---------------------------------------------------------------------------
// Hardware Detection & Curated Hugging Face Catalog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HardwareFit {
    Recommended,
    Tight,
    InsufficientRam,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub total_ram_gb: f64,
    pub available_ram_gb: f64,
    #[serde(default)]
    pub available_commit_gb: f64,
    #[serde(default)]
    pub total_commit_gb: f64,
    pub free_disk_gb: f64,
    #[serde(default)]
    pub system_drive_free_gb: f64,
    #[serde(default)]
    pub storage_root: String,
    #[serde(default)]
    pub storage_source: String,
    pub os: String,
    pub arch: String,
    pub recommended_compute: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuiModelCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub repo_id: String,
    pub gguf_file: String,
    pub mmproj_file: Option<String>,
    pub quant: String,
    pub disk_gb: f64,
    pub peak_ram_gb: f64,
    pub role: String,
    pub summary: String,
    pub action_dialect: String,
    pub fit: HardwareFit,
    pub downloaded: bool,
    #[serde(default)]
    pub has_local_files: bool,
    #[serde(default)]
    pub local_size_mb: u64,
}

#[cfg(windows)]
mod win_guardrails {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[repr(C)]
    #[derive(Default)]
    struct PerformanceInformation {
        cb: u32,
        commit_total: usize,
        commit_limit: usize,
        commit_peak: usize,
        physical_total: usize,
        physical_available: usize,
        system_cache: usize,
        kernel_total: usize,
        kernel_paged: usize,
        kernel_nonpaged: usize,
        page_size: usize,
        handle_count: u32,
        process_count: u32,
        thread_count: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn K32GetPerformanceInfo(
            p_performance_information: *mut PerformanceInformation,
            cb: u32,
        ) -> i32;
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    /// Query system-wide `(avail_phys_bytes, avail_commit_bytes, total_commit_bytes)`.
    pub(super) fn query_system_memory() -> Option<(u64, u64, u64)> {
        let mut info = PerformanceInformation {
            cb: std::mem::size_of::<PerformanceInformation>() as u32,
            ..Default::default()
        };
        let ok = unsafe { K32GetPerformanceInfo(&mut info, info.cb) };
        if ok == 0 || info.page_size == 0 {
            return None;
        }
        let ps = info.page_size as u64;
        let avail_phys = (info.physical_available as u64).saturating_mul(ps);
        let commit_limit = (info.commit_limit as u64).saturating_mul(ps);
        let commit_total = (info.commit_total as u64).saturating_mul(ps);
        let avail_commit = commit_limit.saturating_sub(commit_total);
        Some((avail_phys, avail_commit, commit_limit))
    }

    /// Query free bytes available to the caller for `path` (walking up to nearest existing ancestor).
    pub(super) fn free_disk_bytes_for_path(path: &Path) -> Option<u64> {
        let mut cur = path;
        while !cur.exists() {
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => break,
            }
        }
        let target: &OsStr = cur.as_os_str();
        if target.is_empty() {
            return None;
        }
        let wide: Vec<u16> = target.encode_wide().chain(std::iter::once(0)).collect();
        let mut avail: u64 = 0;
        let mut total: u64 = 0;
        let mut free: u64 = 0;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 {
            None
        } else {
            Some(avail)
        }
    }
}

fn free_disk_gb_for_path(path: &Path, disks: &Disks) -> f64 {
    #[cfg(windows)]
    {
        if let Some(bytes) = win_guardrails::free_disk_bytes_for_path(path) {
            return round1(bytes as f64 / (1024.0 * 1024.0 * 1024.0));
        }
        // If the path explicitly targets a drive/prefix (e.g. Z:\models) that does not
        // exist or is unmounted, return 0.0 instead of falling back to C: (disks.first()).
        if matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        ) {
            return 0.0;
        }
    }
    disks
        .iter()
        .filter(|d| path.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .or_else(|| {
            if matches!(
                path.components().next(),
                Some(std::path::Component::Prefix(_))
            ) {
                None
            } else {
                disks.first()
            }
        })
        .map(|d| round1(d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0)))
        .unwrap_or(0.0)
}

fn system_drive_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(drv) = std::env::var("SystemDrive") {
            let trimmed = drv.trim().trim_end_matches('\\');
            if !trimmed.is_empty() {
                return PathBuf::from(format!("{trimmed}\\"));
            }
        }
        PathBuf::from("C:\\")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/")
    }
}

pub fn detect_hardware_profile() -> HardwareProfile {
    let mut sys = System::new();
    sys.refresh_memory();
    let total_ram_gb = round1(sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0));
    #[allow(unused_mut)]
    let mut available_ram_gb = round1(sys.available_memory() as f64 / (1024.0 * 1024.0 * 1024.0));
    #[allow(unused_mut)]
    let mut available_commit_gb = round1(
        (sys.available_memory().saturating_add(sys.free_swap())) as f64
            / (1024.0 * 1024.0 * 1024.0),
    );
    #[allow(unused_mut)]
    let mut total_commit_gb = round1(
        (sys.total_memory().saturating_add(sys.total_swap())) as f64 / (1024.0 * 1024.0 * 1024.0),
    );

    #[cfg(windows)]
    if let Some((avail_phys, avail_commit, total_commit)) = win_guardrails::query_system_memory() {
        available_ram_gb = round1(avail_phys as f64 / (1024.0 * 1024.0 * 1024.0));
        available_commit_gb = round1(avail_commit as f64 / (1024.0 * 1024.0 * 1024.0));
        total_commit_gb = round1(total_commit as f64 / (1024.0 * 1024.0 * 1024.0));
    }

    let (storage_root_path, storage_source) = effective_storage_root();
    let disks = Disks::new_with_refreshed_list();
    let free_disk_gb = free_disk_gb_for_path(&storage_root_path, &disks);
    let system_drive_free_gb = free_disk_gb_for_path(&system_drive_root(), &disks);

    let recommended_compute = if cfg!(target_os = "macos") {
        "metal".to_string()
    } else {
        "vulkan".to_string()
    };

    HardwareProfile {
        total_ram_gb,
        available_ram_gb,
        available_commit_gb,
        total_commit_gb,
        free_disk_gb,
        system_drive_free_gb,
        storage_root: storage_root_path.to_string_lossy().into_owned(),
        storage_source: storage_source.to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        recommended_compute,
    }
}

pub fn evaluate_download_guardrail(
    free_storage_gb: f64,
    required_disk_gb: f64,
    storage_root: &str,
) -> Result<(), String> {
    let needed = required_disk_gb.max(0.5) + MIN_DOWNLOAD_HEADROOM_GB;
    if free_storage_gb < needed {
        return Err(format!(
            "INSUFFICIENT_DISK_SPACE: storage path '{storage_root}' has {free_storage_gb:.1} GB free, \
             but downloading this model needs at least {needed:.1} GB ({required_disk_gb:.1} GB model + \
             {MIN_DOWNLOAD_HEADROOM_GB:.1} GB headroom). Choose a drive with more free space (e.g. D:\\rhm-models)."
        ));
    }
    Ok(())
}

pub fn evaluate_spawn_guardrail(
    avail_commit_gb: f64,
    system_drive_free_gb: f64,
    estimated_peak_ram_gb: f64,
) -> Result<(), String> {
    let required_commit = estimated_peak_ram_gb.max(2.0) + MIN_COMMIT_HEADROOM_GB;
    if avail_commit_gb < required_commit {
        return Err(format!(
            "INSUFFICIENT_MEMORY_OR_DISK: available system commit memory is {avail_commit_gb:.1} GB, \
             but launching local llama-server requires at least {required_commit:.1} GB \
             ({estimated_peak_ram_gb:.1} GB model + {MIN_COMMIT_HEADROOM_GB:.1} GB headroom). \
             Falling back to fast_native/api."
        ));
    }
    if system_drive_free_gb < MIN_SYSTEM_DRIVE_FREE_GB {
        return Err(format!(
            "INSUFFICIENT_MEMORY_OR_DISK: system drive has only {system_drive_free_gb:.1} GB free \
             (minimum {MIN_SYSTEM_DRIVE_FREE_GB:.1} GB required for pagefile headroom). \
             Falling back to fast_native/api."
        ));
    }
    Ok(())
}

fn estimated_peak_ram_for_config(cfg: &GuiAgentConfig, hw: &HardwareProfile) -> f64 {
    if let Some(ref cid) = cfg.local.catalog_id {
        if let Some(entry) = curated_model_catalog(hw).into_iter().find(|m| &m.id == cid) {
            return entry.peak_ram_gb;
        }
    }
    let model_dir = models_storage_dir().join(sanitize_path_segment(&cfg.local.repo_id));
    let gguf_bytes = fs::metadata(model_dir.join(&cfg.local.gguf_file))
        .map(|m| m.len())
        .unwrap_or(0);
    let mm_bytes = cfg
        .local
        .mmproj_file
        .as_deref()
        .and_then(|m| fs::metadata(model_dir.join(m)).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let total_gb = (gguf_bytes.saturating_add(mm_bytes)) as f64 / (1024.0 * 1024.0 * 1024.0);
    if total_gb > 0.2 {
        round1((total_gb * 1.35 + 1.2).max(3.0))
    } else {
        5.0
    }
}

pub fn estimate_fit(total_ram_gb: f64, peak_ram_gb: f64) -> HardwareFit {
    if total_ram_gb <= 0.0 {
        return HardwareFit::Tight;
    }
    if total_ram_gb >= peak_ram_gb + 5.0 {
        HardwareFit::Recommended
    } else if total_ram_gb >= peak_ram_gb + 1.5 {
        HardwareFit::Tight
    } else {
        HardwareFit::InsufficientRam
    }
}

pub fn curated_model_catalog(hw: &HardwareProfile) -> Vec<GuiModelCatalogEntry> {
    let raw = [
        (
            "qwen3-vl-4b-q4km",
            "Qwen3-VL 4B Instruct (Q4_K_M - Primary 16 GB pick)",
            "unsloth/Qwen3-VL-4B-Instruct-GGUF",
            "Qwen3-VL-4B-Instruct-Q4_K_M.gguf",
            Some("mmproj-F16.gguf"),
            "Q4_K_M",
            3.8,
            5.5,
            "full_gui_agent",
            "59.5% ScreenSpot-Pro. Best overall 16 GB RAM local GUI grounder & agent (Instruct > Thinking).",
            "json",
        ),
        (
            "holo2-4b-q4km",
            "Holo2 4B (Q4_K_M - Pure Grounder, Apache-2.0)",
            "Hcompany/Holo2-4B-GGUF",
            "Holo2-4B-Q4_K_M.gguf",
            Some("mmproj-Holo2-4B-Q8_0.gguf"),
            "Q4_K_M",
            3.7,
            5.5,
            "fast_grounding",
            "57.2% ScreenSpot-Pro (#4 open). Purpose-built high-precision UI grounder for 16 GB hosts.",
            "json",
        ),
        (
            "qwen3-vl-2b-q4km",
            "Qwen3-VL 2B Instruct (Q4_K_M - Ultra-Light)",
            "unsloth/Qwen3-VL-2B-Instruct-GGUF",
            "Qwen3-VL-2B-Instruct-Q4_K_M.gguf",
            Some("mmproj-F16.gguf"),
            "Q4_K_M",
            2.5,
            4.0,
            "fast_grounding",
            "Ultra-lightweight local vision fallback for tight RAM laptops and CPU-only hosts.",
            "json",
        ),
        (
            "holo2-8b-q4km",
            "Holo2 8B (Q4_K_M - 24-32 GB RAM)",
            "Hcompany/Holo2-8B-GGUF",
            "Holo2-8B-Q4_K_M.gguf",
            Some("mmproj-Holo2-8B-Q8_0.gguf"),
            "Q4_K_M",
            6.2,
            9.0,
            "fast_grounding",
            "58.9% ScreenSpot-Pro (#3 open). High-accuracy UI grounding for 24-32 GB RAM workstations.",
            "json",
        ),
        (
            "fara1.5-9b-q4km",
            "Microsoft Fara1.5 9B (Q4_K_M - 24-32 GB RAM)",
            "microsoft/Fara1.5-9B-GGUF",
            "Fara1.5-9B-Q4_K_M.gguf",
            Some("mmproj-Fara1.5-9B-Q8_0.gguf"),
            "Q4_K_M",
            6.5,
            9.5,
            "full_gui_agent",
            "86.6% WebVoyager with built-in critical-point safety pauses. Recommended for 24-32 GB RAM.",
            "json",
        ),
    ];
    let models_root = models_storage_dir();
    raw.into_iter()
        .map(
            |(id, name, repo, gguf, mmproj, quant, disk, ram, role, summary, dialect)| {
                let model_dir = models_root.join(sanitize_path_segment(repo));
                let gguf_path = model_dir.join(gguf);
                let mmproj_path = mmproj.map(|m| model_dir.join(m));
                let downloaded =
                    gguf_path.is_file() && mmproj_path.as_ref().is_none_or(|p| p.is_file());
                let mut local_bytes: u64 = 0;
                for candidate in [
                    Some(gguf_path.clone()),
                    Some(model_dir.join(format!("{gguf}.part"))),
                    mmproj_path.clone(),
                    mmproj.map(|m| model_dir.join(format!("{m}.part"))),
                ]
                .into_iter()
                .flatten()
                {
                    if let Ok(meta) = fs::metadata(&candidate) {
                        if meta.is_file() {
                            local_bytes = local_bytes.saturating_add(meta.len());
                        }
                    }
                }
                let has_local_files = local_bytes > 0;
                let local_size_mb = local_bytes / (1024 * 1024);
                GuiModelCatalogEntry {
                    id: id.to_string(),
                    display_name: name.to_string(),
                    repo_id: repo.to_string(),
                    gguf_file: gguf.to_string(),
                    mmproj_file: mmproj.map(ToOwned::to_owned),
                    quant: quant.to_string(),
                    disk_gb: disk,
                    peak_ram_gb: ram,
                    role: role.to_string(),
                    summary: summary.to_string(),
                    action_dialect: dialect.to_string(),
                    fit: estimate_fit(hw.total_ram_gb, ram),
                    downloaded,
                    has_local_files,
                    local_size_mb,
                }
            },
        )
        .collect()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

// ---------------------------------------------------------------------------
// Config Storage & Global State
// ---------------------------------------------------------------------------

static STATE_REVISION: AtomicU64 = AtomicU64::new(1);

pub fn state_revision() -> u64 {
    STATE_REVISION.load(Ordering::Relaxed)
}

fn bump_revision() {
    STATE_REVISION.fetch_add(1, Ordering::Relaxed);
}

pub fn config_dir() -> PathBuf {
    if let Ok(value) = std::env::var("MESH_CONFIG_DIR") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home_dir().join(".config").join("remote-harness-mcp")
}

pub fn config_path() -> PathBuf {
    config_dir().join("gui_agent.json")
}

/// Resolve the active root directory for large GUI Agent assets (`models/` and `runtimes/`).
///
/// Precedence:
/// 1. `RHM_GUI_STORAGE_DIR` environment variable (explicit override)
/// 2. `local.storage_dir` in `gui_agent.json` (user-selected folder, e.g. `D:\rhm-models`)
/// 3. Default `config_dir()` (`~/.config/remote-harness-mcp`)
pub fn effective_storage_root() -> (PathBuf, &'static str) {
    if let Ok(value) = std::env::var("RHM_GUI_STORAGE_DIR") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), "env");
        }
    }
    let cfg = load_config();
    if let Some(dir) = cfg
        .local
        .storage_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (PathBuf::from(dir), "config");
    }
    (config_dir(), "default")
}

pub fn models_storage_dir() -> PathBuf {
    effective_storage_root().0.join("models").join("gui-agent")
}

pub fn runtime_storage_dir() -> PathBuf {
    effective_storage_root().0.join("runtimes").join("llama")
}

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.trim().is_empty() {
                return PathBuf::from(profile);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(".")
}

fn sanitize_path_segment(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

static HUD_CONFIG_SYNCED: std::sync::Once = std::sync::Once::new();

pub fn load_config() -> GuiAgentConfig {
    let path = config_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return GuiAgentConfig::default();
    };
    let mut cfg: GuiAgentConfig = serde_json::from_str(&raw).unwrap_or_default();
    cfg.normalize();
    let hud_enabled = cfg.hud_annotations_enabled;
    HUD_CONFIG_SYNCED.call_once(|| {
        crate::gui_hud_overlay::set_hud_annotations_enabled(hud_enabled);
    });
    cfg
}

pub fn save_config(cfg: &GuiAgentConfig) -> Result<(), String> {
    let mut normalized = cfg.clone();
    normalized.normalize();
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("failed to serialize gui_agent config: {e}"))?;
    fs::write(&tmp, body).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
    bump_revision();
    Ok(())
}

pub const LIVE_FAILURE_THRESHOLD: u32 = 3;

static LIVE_HEALTH: OnceLock<Mutex<LiveHealthSnapshot>> = OnceLock::new();

fn live_health_lock() -> &'static Mutex<LiveHealthSnapshot> {
    LIVE_HEALTH.get_or_init(|| {
        Mutex::new(LiveHealthSnapshot {
            failure_threshold: LIVE_FAILURE_THRESHOLD,
            ..Default::default()
        })
    })
}

pub fn live_health_snapshot() -> LiveHealthSnapshot {
    let mut snap = live_health_lock()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    snap.failure_threshold = LIVE_FAILURE_THRESHOLD;
    snap
}

/// Extract a concise, user-facing error code from a Live API/WS failure string.
pub fn classify_live_error_code(err: &str) -> String {
    let trimmed = err.trim();
    if let Some(pos) = trimmed.find("HTTP ") {
        let rest = &trimmed[pos + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3 {
            return format!("HTTP_{digits}");
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("direct tls websocket") || lower.contains("wss://") {
        return "WS_TLS_UNSUPPORTED".to_string();
    }
    if lower.contains("401 unauthorized") || lower.contains("unauthorized") {
        return "HTTP_401".to_string();
    }
    if lower.contains("403 forbidden") || lower.contains("forbidden") {
        return "HTTP_403".to_string();
    }
    if lower.contains("404 not found") || lower.contains("not found") {
        return "HTTP_404".to_string();
    }
    if lower.contains("429") || lower.contains("rate limit") || lower.contains("quota") {
        return "HTTP_429".to_string();
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return "TIMEOUT".to_string();
    }
    if lower.contains("refused") || lower.contains("10061") {
        return "CONNECTION_REFUSED".to_string();
    }
    if lower.contains("dns") || lower.contains("no such host") || lower.contains("failed to lookup")
    {
        return "DNS_ERROR".to_string();
    }
    if lower.contains("handshake") {
        return "WS_HANDSHAKE_FAILED".to_string();
    }
    if lower.contains("live ws") || lower.contains("websocket") {
        return "WS_CONNECT_ERROR".to_string();
    }
    if lower.contains("missing base_url") || lower.contains("must not be empty") {
        return "INVALID_CONFIG".to_string();
    }
    "LIVE_CONNECT_ERROR".to_string()
}

fn mark_live_verified(base_url: &str, model: &str) {
    let mut guard = live_health_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.verified = true;
    guard.fallback_active = false;
    guard.consecutive_failures = 0;
    guard.failure_threshold = LIVE_FAILURE_THRESHOLD;
    guard.last_error_code = None;
    guard.last_error = None;
    guard.last_checked_unix_sec = Some(now_unix_sec());
    guard.checked_base_url = Some(base_url.trim().trim_end_matches('/').to_string());
    guard.checked_model = Some(model.trim().to_string());
    drop(guard);
    bump_revision();
}

pub fn reset_live_health() {
    let mut guard = live_health_lock().lock().unwrap_or_else(|p| p.into_inner());
    let had_state = guard.verified
        || guard.fallback_active
        || guard.consecutive_failures > 0
        || guard.last_error.is_some();
    *guard = LiveHealthSnapshot {
        failure_threshold: LIVE_FAILURE_THRESHOLD,
        ..Default::default()
    };
    drop(guard);
    if had_state {
        bump_revision();
    }
}

fn record_live_probe_failure(base_url: &str, model: &str, err: &str) -> LiveHealthSnapshot {
    let code = classify_live_error_code(err);
    let mut guard = live_health_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.verified = false;
    guard.fallback_active = true;
    guard.consecutive_failures = LIVE_FAILURE_THRESHOLD;
    guard.failure_threshold = LIVE_FAILURE_THRESHOLD;
    guard.last_error_code = Some(code);
    guard.last_error = Some(err.to_string());
    guard.last_checked_unix_sec = Some(now_unix_sec());
    guard.checked_base_url = Some(base_url.trim().trim_end_matches('/').to_string());
    guard.checked_model = Some(model.trim().to_string());
    let snap = guard.clone();
    drop(guard);
    bump_revision();
    snap
}

/// Record a runtime Live connection error during `gui_live_navigate`.
/// Returns `(tripped_to_fallback, updated_snapshot)`.
pub fn record_live_runtime_connection_error(
    base_url: &str,
    model: &str,
    err: &str,
) -> (bool, LiveHealthSnapshot) {
    let code = classify_live_error_code(err);
    let mut guard = live_health_lock().lock().unwrap_or_else(|p| p.into_inner());
    guard.consecutive_failures = guard.consecutive_failures.saturating_add(1);
    guard.failure_threshold = LIVE_FAILURE_THRESHOLD;
    guard.last_error_code = Some(code);
    guard.last_error = Some(err.to_string());
    guard.last_checked_unix_sec = Some(now_unix_sec());
    guard.checked_base_url = Some(base_url.trim().trim_end_matches('/').to_string());
    guard.checked_model = Some(model.trim().to_string());
    let tripped = guard.consecutive_failures >= LIVE_FAILURE_THRESHOLD;
    if tripped {
        guard.verified = false;
        guard.fallback_active = true;
    }
    let snap = guard.clone();
    drop(guard);
    bump_revision();
    (tripped, snap)
}

fn record_live_runtime_success(base_url: &str, model: &str) {
    let needs_update = {
        let guard = live_health_lock().lock().unwrap_or_else(|p| p.into_inner());
        !guard.verified
            || guard.fallback_active
            || guard.consecutive_failures > 0
            || guard.last_error.is_some()
    };
    if needs_update {
        mark_live_verified(base_url, model);
    }
}

/// Probe the configured Live model endpoint and update Live health state.
pub fn verify_live_model_availability(cfg: &GuiAgentConfig) -> Result<Value, String> {
    let res = test_api_endpoint_with_mode(
        &cfg.api.base_url,
        cfg.api.api_key.as_deref(),
        Some(cfg.api.model.as_str()),
        cfg.api.transport_mode,
    );
    match res {
        Ok(val) => {
            mark_live_verified(&cfg.api.base_url, &cfg.api.model);
            Ok(val)
        }
        Err(err) => {
            record_live_probe_failure(&cfg.api.base_url, &cfg.api.model, &err);
            Err(err)
        }
    }
}

/// Spawn a non-blocking startup probe when GUI Agent is already enabled in Live API mode.
pub fn probe_live_on_startup_if_needed() {
    let cfg = load_config();
    if cfg.is_active() && cfg.backend == GuiAgentBackend::Api && cfg.api.uses_live_stream() {
        let _ = thread::Builder::new()
            .name("rhm-gui-live-probe".to_string())
            .spawn(move || {
                let _ = verify_live_model_availability(&cfg);
            });
    }
}

pub fn is_enabled() -> bool {
    load_config().is_active()
}

/// Returns true when GUI Agent is enabled, configured with the API backend,
/// using a Live Video Stream protocol, AND verified reachable (not tripped into fallback).
pub fn is_live_api_active() -> bool {
    let cfg = load_config();
    let health = live_health_snapshot();
    is_live_api_active_for(&cfg, &health)
}

pub fn is_live_api_active_for(cfg: &GuiAgentConfig, health: &LiveHealthSnapshot) -> bool {
    cfg.is_active()
        && cfg.backend == GuiAgentBackend::Api
        && cfg.api.uses_live_stream()
        && health.verified
        && !health.fallback_active
        && health.checked_base_url.as_deref() == Some(cfg.api.base_url.trim().trim_end_matches('/'))
        && health.checked_model.as_deref() == Some(cfg.api.model.trim())
}

/// Build concise MCP `initialize.instructions` for GUI Agent when enabled.
/// Returns `None` when GUI Agent is disabled/unconfigured so no instructions leak.
pub fn build_initialize_instructions() -> Option<String> {
    let cfg = load_config();
    let health = live_health_snapshot();
    build_initialize_instructions_for(&cfg, &health)
}

pub fn build_initialize_instructions_for(
    cfg: &GuiAgentConfig,
    health: &LiveHealthSnapshot,
) -> Option<String> {
    if !cfg.is_active() {
        return None;
    }
    if is_live_api_active_for(cfg, health) {
        let proto = match cfg.api.effective_protocol() {
            "gemini_bidi" => "Gemini Live (Bidi WS)",
            "openai_realtime" => "GPT Realtime (WS)",
            other => other,
        };
        let model = cfg.api.model.trim();
        let model_note = if model.is_empty() {
            String::new()
        } else {
            format!(", model `{model}`")
        };
        return Some(format!(
            "GUI Agent Live Mode is ON ({proto}{model_note}).\n\
             - Use `gui_live_navigate` for desktop screen inspection, visual navigation, clicking, typing, and multi-step GUI tasks — it streams the live screen to the connected live vision model and executes real-time actions directly."
        ));
    }

    let mode_label = if cfg.backend == GuiAgentBackend::Api && cfg.api.uses_live_stream() {
        "standard screenshot/plan fallback (Live model unavailable)"
    } else {
        match cfg.backend {
            GuiAgentBackend::FastNative => "fast_native (UIA + OCR + screenshots)",
            GuiAgentBackend::Api => "screenshot_http (Vision API + screenshots)",
            GuiAgentBackend::LocalHf => "local_hf (local VLM + screenshots)",
        }
    };
    Some(format!(
        "GUI Agent is ON (standard screenshot/plan mode: {mode_label}).\n\
         - Use `gui_agent` (`mode='observe'`, `mode='plan'`, `mode='act'`, `mode='locate'`, `mode='zoom'`) together with `screen_capture` and `desktop_input` for desktop GUI navigation and step-by-step verification."
    ))
}

pub fn snapshot() -> GuiAgentSnapshot {
    let cfg = load_config();
    let hw = detect_hardware_profile();
    let live_health = live_health_snapshot();
    let live_tool_active = is_live_api_active_for(&cfg, &live_health);
    GuiAgentSnapshot {
        schema_version: cfg.schema_version,
        enabled: cfg.enabled,
        configured: cfg.is_configured(),
        active: cfg.is_active(),
        live_tool_active,
        backend: cfg.backend,
        local: cfg.local.clone(),
        api: SanitizedApiBackend {
            base_url: cfg.api.base_url.clone(),
            has_api_key: cfg.api.has_api_key(),
            api_key_hint: cfg.api.api_key_hint(),
            model: cfg.api.model.clone(),
            transport_mode: cfg.api.transport_mode,
            detected_protocol: cfg.api.effective_protocol().to_string(),
            orchestrator_endpoint_id: cfg.api.orchestrator_endpoint_id.clone(),
        },
        live_health,
        default_max_steps: cfg.default_max_steps,
        confirm_destructive: cfg.confirm_destructive,
        kill_switch_enabled: cfg.kill_switch_enabled,
        hardware: hw,
        runtime: runtime_status_snapshot(),
        state_revision: state_revision(),
    }
}

// ---------------------------------------------------------------------------
// Managed Local Runtime (llama-server + Hugging Face Downloader)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RuntimeStatusSnapshot {
    pub state: String,
    pub running: bool,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub loaded_model: Option<String>,
    pub current_file: Option<String>,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
    pub percent: f64,
    pub message: Option<String>,
    pub llama_server_found: bool,
}

struct ManagedRuntime {
    child: Option<Child>,
    pid: Option<u32>,
    running: bool,
    #[cfg(windows)]
    job: Option<crate::shell_tools::WinJobObject>,
    port: Option<u16>,
    loaded_model: Option<String>,
    last_used_unix_sec: u64,
    state: String,
    current_file: Option<String>,
    bytes_downloaded: u64,
    bytes_total: u64,
    message: Option<String>,
}

impl Default for ManagedRuntime {
    fn default() -> Self {
        Self {
            child: None,
            pid: None,
            running: false,
            #[cfg(windows)]
            job: None,
            port: None,
            loaded_model: None,
            last_used_unix_sec: 0,
            state: "idle".to_string(),
            current_file: None,
            bytes_downloaded: 0,
            bytes_total: 0,
            message: None,
        }
    }
}

static RUNTIME: OnceLock<Mutex<ManagedRuntime>> = OnceLock::new();

fn runtime_lock() -> &'static Mutex<ManagedRuntime> {
    RUNTIME.get_or_init(|| Mutex::new(ManagedRuntime::default()))
}

fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn find_llama_server_binary() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    let managed = runtime_storage_dir().join(exe_name);
    if managed.is_file() {
        return Some(managed);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn runtime_status_snapshot() -> RuntimeStatusSnapshot {
    let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(ref mut child) = rt.child {
        if let Ok(Some(_)) = child.try_wait() {
            rt.child = None;
            rt.pid = None;
            rt.running = false;
            rt.loaded_model = None;
            if rt.state == "ready" {
                rt.state = "idle".to_string();
            }
        }
    }
    let running = rt.running || rt.child.is_some();
    let pid = rt.child.as_ref().map(Child::id).or(rt.pid);
    let percent = if rt.bytes_total > 0 {
        round1((rt.bytes_downloaded as f64 / rt.bytes_total as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    RuntimeStatusSnapshot {
        state: rt.state.clone(),
        running,
        pid,
        port: rt.port,
        loaded_model: rt.loaded_model.clone(),
        current_file: rt.current_file.clone(),
        bytes_downloaded: rt.bytes_downloaded,
        bytes_total: rt.bytes_total,
        percent,
        message: rt.message.clone(),
        llama_server_found: find_llama_server_binary().is_some(),
    }
}

fn start_lock() -> &'static Mutex<()> {
    static START_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    START_LOCK.get_or_init(|| Mutex::new(()))
}

fn llama_pid_path() -> PathBuf {
    runtime_storage_dir().join("llama_server.pid")
}

fn read_llama_pid_file() -> Option<(u32, u16, String)> {
    let raw = fs::read_to_string(llama_pid_path()).ok()?;
    let mut lines = raw.lines();
    let pid: u32 = lines.next()?.trim().parse().ok()?;
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let model_key = lines.next().unwrap_or("").trim().to_string();
    Some((pid, port, model_key))
}

fn write_llama_pid_file(pid: u32, port: u16, model_key: &str) {
    let path = llama_pid_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{pid}\n{port}\n{model_key}\n"));
}

fn terminate_pid(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn terminate_stray_llama_servers() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill")
            .args(["/IM", "llama-server.exe", "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("pkill")
            .args(["-9", "-x", "llama-server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn stop_local_runtime() -> Result<(), String> {
    let (child_pid, reused_pid) = {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        let child_pid = rt.child.as_ref().map(Child::id);
        let reused_pid = rt.pid.take();
        #[cfg(windows)]
        if let Some(job) = rt.job.take() {
            let _ = job.terminate();
        }
        if let Some(mut child) = rt.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        rt.running = false;
        rt.loaded_model = None;
        rt.port = None;
        rt.state = "idle".to_string();
        rt.message = Some("Local runtime stopped".to_string());
        (child_pid, reused_pid)
    };
    if let Some(pid) = reused_pid {
        if Some(pid) != child_pid {
            terminate_pid(pid);
        }
    }
    if let Some((file_pid, _, _)) = read_llama_pid_file() {
        if Some(file_pid) != child_pid && Some(file_pid) != reused_pid {
            terminate_pid(file_pid);
        }
    }
    let _ = fs::remove_file(llama_pid_path());
    bump_revision();
    Ok(())
}

/// Download a single file from Hugging Face Hub with HTTP `Range` resume.
pub fn download_hf_file(repo_id: &str, filename: &str, dest_dir: &Path) -> Result<PathBuf, String> {
    if repo_id.contains("..") || filename.contains("..") {
        return Err("invalid Hugging Face repo_id or filename".to_string());
    }
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create model dir {}: {e}", dest_dir.display()))?;
    let final_path = dest_dir.join(filename);
    if final_path.is_file() {
        return Ok(final_path);
    }
    let part_path = dest_dir.join(format!("{filename}.part"));
    let existing_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);

    let url = format!("https://huggingface.co/{repo_id}/resolve/main/{filename}");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("http client init failed: {e}"))?;

    let mut req = client.get(&url);
    if existing_len > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
    }
    if let Ok(token) = std::env::var("HF_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
    }

    let mut resp = req
        .send()
        .map_err(|e| format!("Hugging Face download failed for {url}: {e}"))?;
    let status = resp.status();
    if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!("Hugging Face returned HTTP {status} for {url}"));
    }

    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
    let content_len = resp.content_length().unwrap_or(0);
    let total = if resumed {
        existing_len + content_len
    } else {
        content_len
    };

    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        rt.state = "downloading_model".to_string();
        rt.current_file = Some(filename.to_string());
        rt.bytes_downloaded = if resumed { existing_len } else { 0 };
        rt.bytes_total = total;
        rt.message = Some(format!("Downloading {filename}"));
    }
    bump_revision();

    let mut file = if resumed {
        OpenOptions::new()
            .append(true)
            .open(&part_path)
            .map_err(|e| format!("failed to reopen {}: {e}", part_path.display()))?
    } else {
        fs::File::create(&part_path)
            .map_err(|e| format!("failed to create {}: {e}", part_path.display()))?
    };

    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = if resumed { existing_len } else { 0 };
    loop {
        let n = resp
            .read(&mut buf)
            .map_err(|e| format!("download read error for {filename}: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("disk write error for {filename}: {e}"))?;
        downloaded += n as u64;
        if let Ok(mut rt) = runtime_lock().try_lock() {
            rt.bytes_downloaded = downloaded;
        }
    }
    file.flush()
        .map_err(|e| format!("flush error for {filename}: {e}"))?;
    drop(file);

    fs::rename(&part_path, &final_path)
        .map_err(|e| format!("failed to finalize {}: {e}", final_path.display()))?;
    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        rt.bytes_downloaded = downloaded;
        rt.bytes_total = downloaded;
        rt.message = Some(format!("Downloaded {filename}"));
    }
    bump_revision();
    Ok(final_path)
}

/// Ensure the local `llama-server` process is running for `cfg.local`.
pub fn ensure_local_runtime_started(cfg: &GuiAgentConfig) -> Result<String, String> {
    let _start_guard = start_lock().lock().unwrap_or_else(|p| p.into_inner());
    let port = cfg.local.llama_port;
    let model_key = format!("{}/{}", cfg.local.repo_id, cfg.local.gguf_file);
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let health_url = format!("http://127.0.0.1:{port}/health");

    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ref mut child) = rt.child {
            if matches!(child.try_wait(), Ok(None))
                && rt.port == Some(port)
                && rt.loaded_model.as_deref() == Some(model_key.as_str())
            {
                rt.last_used_unix_sec = now_unix_sec();
                return Ok(base_url);
            }
        }
    }

    let health_client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| format!("http client init failed: {e}"))?;

    // Check whether an existing managed llama-server (from a previous session) is
    // already healthy on this port for the exact same model; if so, reuse it rather
    // than spawning a duplicate process.
    if let Some((file_pid, file_port, file_model)) = read_llama_pid_file() {
        if file_port == port && file_model == model_key {
            if let Ok(resp) = health_client.get(&health_url).send() {
                if resp.status().is_success() {
                    let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
                    rt.pid = Some(file_pid);
                    rt.running = true;
                    rt.port = Some(port);
                    rt.loaded_model = Some(model_key);
                    rt.state = "ready".to_string();
                    rt.last_used_unix_sec = now_unix_sec();
                    rt.message = Some("Ready (reused existing llama-server)".to_string());
                    bump_revision();
                    spawn_idle_unload_watcher(cfg.local.idle_unload_sec);
                    return Ok(base_url);
                }
            }
        }
    }

    let binary = find_llama_server_binary().ok_or_else(|| {
        format!(
            "llama-server binary not found in {} or PATH. Install llama.cpp or download it from the GUI Agent tab.",
            runtime_storage_dir().display()
        )
    })?;

    let model_dir = models_storage_dir().join(sanitize_path_segment(&cfg.local.repo_id));
    let gguf_path = model_dir.join(&cfg.local.gguf_file);
    if !gguf_path.is_file() {
        return Err(format!(
            "local GGUF model not downloaded yet: {}",
            gguf_path.display()
        ));
    }

    let _ = stop_local_runtime();
    // If a stray unmanaged llama-server is still holding the port, terminate it
    // before checking free commit memory so we measure accurately.
    if health_client.get(&health_url).send().is_ok() {
        terminate_stray_llama_servers();
        thread::sleep(Duration::from_millis(400));
    }

    // Pre-flight system commit RAM & system-drive disk guardrail.
    let hw = detect_hardware_profile();
    let est_peak_ram = estimated_peak_ram_for_config(cfg, &hw);
    if let Err(err) = evaluate_spawn_guardrail(
        hw.available_commit_gb,
        hw.system_drive_free_gb,
        est_peak_ram,
    ) {
        {
            let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
            rt.state = "guardrail_blocked".to_string();
            rt.message = Some(err.clone());
        }
        bump_revision();
        return Err(err);
    }

    let ctx_size = cfg.local.context_size.clamp(1024, MAX_CONTEXT_SIZE);
    let mut cmd = Command::new(&binary);
    cmd.arg("-m")
        .arg(&gguf_path)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("-ngl")
        .arg(cfg.local.gpu_layers.to_string())
        .arg("-c")
        .arg(ctx_size.to_string())
        .arg("-np")
        .arg("1")
        .arg("-fa")
        .arg("on")
        .arg("-ctk")
        .arg("q8_0")
        .arg("-ctv")
        .arg("q8_0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(ref mmproj) = cfg.local.mmproj_file {
        let mm_path = model_dir.join(mmproj);
        if !mm_path.is_file() {
            return Err(format!(
                "mmproj file not downloaded yet: {}",
                mm_path.display()
            ));
        }
        cmd.arg("--mmproj").arg(&mm_path);
        if cfg.local.no_mmproj_offload {
            cmd.arg("--no-mmproj-offload");
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(windows)]
    let win_job = crate::shell_tools::WinJobObject::new()
        .map_err(|e| format!("failed to create Windows Job Object for llama-server: {e}"))?;

    #[allow(unused_mut)]
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch llama-server ({}): {e}", binary.display()))?;

    #[cfg(windows)]
    if let Err(err) = win_job.assign_child(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "failed to assign llama-server to Windows Job Object (kill-on-close): {err}"
        ));
    }

    let child_pid = child.id();
    write_llama_pid_file(child_pid, port, &model_key);

    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        rt.child = Some(child);
        rt.pid = Some(child_pid);
        rt.running = true;
        #[cfg(windows)]
        {
            rt.job = Some(win_job);
        }
        rt.port = Some(port);
        rt.loaded_model = Some(model_key);
        rt.last_used_unix_sec = now_unix_sec();
        rt.state = "starting".to_string();
        rt.message = Some(format!("Starting llama-server on 127.0.0.1:{port}"));
    }
    bump_revision();

    // Poll /health up to 60 seconds for model load.
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(resp) = health_client.get(&health_url).send() {
            if resp.status().is_success() {
                let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
                rt.state = "ready".to_string();
                rt.last_used_unix_sec = now_unix_sec();
                rt.message = Some("Ready".to_string());
                bump_revision();
                spawn_idle_unload_watcher(cfg.local.idle_unload_sec);
                return Ok(base_url);
            }
        }
        thread::sleep(Duration::from_millis(250));
    }

    let _ = stop_local_runtime();
    Err(format!(
        "llama-server did not become healthy on 127.0.0.1:{port} within 60s"
    ))
}

fn spawn_idle_unload_watcher(idle_sec: u64) {
    if idle_sec == 0 {
        return;
    }
    static WATCHER_STARTED: OnceLock<()> = OnceLock::new();
    WATCHER_STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("rhm-gui-idle-unload".to_string())
            .spawn(move || loop {
                thread::sleep(Duration::from_secs(15));
                let cfg = load_config();
                let timeout = cfg.local.idle_unload_sec;
                if timeout == 0 {
                    continue;
                }
                let should_stop = {
                    let rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
                    rt.running
                        && (rt.child.is_some() || rt.pid.is_some())
                        && now_unix_sec().saturating_sub(rt.last_used_unix_sec) >= timeout
                };
                if should_stop {
                    let _ = stop_local_runtime();
                }
            });
    });
}

// ---------------------------------------------------------------------------
// Action & Coordinate Parser (JSON + UI-TARS Dialect)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedGuiAction {
    Click {
        x: i64,
        y: i64,
        button: String,
        count: u32,
    },
    Move {
        x: i64,
        y: i64,
    },
    Drag {
        x: i64,
        y: i64,
        to_x: i64,
        to_y: i64,
    },
    TypeText {
        text: String,
    },
    KeyPress {
        keys: Vec<String>,
    },
    Scroll {
        x: Option<i64>,
        y: Option<i64>,
        delta_y: i64,
    },
    Wait {
        ms: u64,
    },
    Sequence {
        steps: Vec<Value>,
    },
    Done {
        summary: String,
    },
    NeedsConfirmation {
        reason: String,
        proposed_action: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedModelStep {
    pub thought: Option<String>,
    pub action: ParsedGuiAction,
}

/// Scale model coordinates to actual screen pixels.
/// If `coord_space == "normalized_1000"` (or UI-TARS 0..=1000 box), maps
/// `[0, 1000]` onto `[0, screen_w/screen_h]`. Otherwise clamps to screen bounds.
pub fn scale_coord(raw: i64, screen_dim: i64, normalized_1000: bool) -> i64 {
    if screen_dim <= 0 {
        return raw.max(0);
    }
    if normalized_1000 {
        let clamped = raw.clamp(0, 1000);
        ((clamped as f64 / 1000.0) * (screen_dim - 1) as f64).round() as i64
    } else {
        raw.clamp(0, screen_dim - 1)
    }
}

/// Parse a VLM response into a structured [`ParsedModelStep`].
/// Supports both JSON objects (optionally fenced in ```json) and UI-TARS syntax
/// (`Thought: ...\nAction: click(start_box='(x,y)')`).
pub fn parse_model_step(
    raw: &str,
    screen_w: i64,
    screen_h: i64,
) -> Result<ParsedModelStep, String> {
    let trimmed = raw.trim();
    if let Some(json_str) = extract_json_object(trimmed) {
        let parsed = serde_json::from_str::<Value>(json_str).or_else(|_| {
            let fixed = sanitize_malformed_json_coords(json_str);
            serde_json::from_str::<Value>(&fixed)
        });
        if let Ok(val) = parsed {
            if let Ok(step) = parse_json_step(&val, screen_w, screen_h) {
                return Ok(step);
            }
        }
    }
    parse_ui_tars_step(trimmed, screen_w, screen_h)
}

/// Repair hallucinated bare numbers inside JSON objects produced by small VLMs,
/// e.g. `{"action":"click","x":392,109,"y":109}` -> `{"action":"click","x":392,"y":109}`.
/// Preserves strings and JSON arrays untouched.
fn sanitize_malformed_json_coords(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;
    let mut array_depth: usize = 0;
    let mut obj_depth: usize = 0;

    while i < bytes.len() {
        let ch = bytes[i] as char;
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
                i += 1;
            }
            '{' => {
                obj_depth += 1;
                out.push(ch);
                i += 1;
            }
            '}' => {
                obj_depth = obj_depth.saturating_sub(1);
                out.push(ch);
                i += 1;
            }
            '[' => {
                array_depth += 1;
                out.push(ch);
                i += 1;
            }
            ']' => {
                array_depth = array_depth.saturating_sub(1);
                out.push(ch);
                i += 1;
            }
            ',' if obj_depth > 0 && array_depth == 0 => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j] as char).is_ascii_whitespace() {
                    j += 1;
                }
                let starts_num =
                    j < bytes.len() && ((bytes[j] as char).is_ascii_digit() || bytes[j] == b'-');
                if starts_num {
                    let mut k = j;
                    if bytes[k] == b'-' {
                        k += 1;
                    }
                    let digits_start = k;
                    while k < bytes.len()
                        && ((bytes[k] as char).is_ascii_digit() || bytes[k] == b'.')
                    {
                        k += 1;
                    }
                    let mut after = k;
                    while after < bytes.len() && (bytes[after] as char).is_ascii_whitespace() {
                        after += 1;
                    }
                    if k > digits_start
                        && after < bytes.len()
                        && (bytes[after] == b',' || bytes[after] == b'}')
                    {
                        i = k;
                        continue;
                    }
                }
                out.push(ch);
                i += 1;
            }
            c if obj_depth > 0 && array_depth == 0 && (c.is_ascii_alphabetic() || c == '_') => {
                // Quote unquoted JSON keys like `y:105` -> `"y":105` produced by small VLMs.
                let mut k = i;
                while k < bytes.len()
                    && ((bytes[k] as char).is_ascii_alphanumeric() || bytes[k] == b'_')
                {
                    k += 1;
                }
                let mut after = k;
                while after < bytes.len() && (bytes[after] as char).is_ascii_whitespace() {
                    after += 1;
                }
                let word = &input[i..k];
                if after < bytes.len()
                    && bytes[after] == b':'
                    && !matches!(word, "true" | "false" | "null")
                {
                    out.push('"');
                    out.push_str(word);
                    out.push('"');
                    i = k;
                } else {
                    out.push_str(word);
                    i = k;
                }
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end > start {
        Some(&text[start..=end])
    } else {
        None
    }
}

fn json_param<'a>(val: &'a Value, key: &str) -> Option<&'a Value> {
    val.get(key).or_else(|| {
        for container in [
            "action parameters",
            "action_parameters",
            "parameters",
            "params",
            "args",
        ] {
            if let Some(v) = val.get(container).and_then(|c| c.get(key)) {
                return Some(v);
            }
        }
        None
    })
}

fn json_i64(val: &Value, key: &str) -> Option<i64> {
    json_param(val, key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
}

fn parse_json_step(val: &Value, screen_w: i64, screen_h: i64) -> Result<ParsedModelStep, String> {
    let thought = val
        .get("thought")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let norm = json_param(val, "coord_space")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("normalized_1000"));
    let action_name = val
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'action' field in JSON".to_string())?
        .to_ascii_lowercase();

    let action = match action_name.as_str() {
        "click" | "left_click" | "double_click" | "right_click" => {
            let x = json_i64(val, "x").ok_or("click missing 'x'")?;
            let y = json_i64(val, "y").ok_or("click missing 'y'")?;
            let button = json_param(val, "button")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    if action_name == "right_click" {
                        "right".to_string()
                    } else {
                        "left".to_string()
                    }
                });
            let count = json_i64(val, "count")
                .map(|c| c.max(1) as u32)
                .unwrap_or(if action_name == "double_click" { 2 } else { 1 });
            ParsedGuiAction::Click {
                x: scale_coord(x, screen_w, norm),
                y: scale_coord(y, screen_h, norm),
                button,
                count,
            }
        }
        "move" => {
            let x = json_i64(val, "x").ok_or("move missing x")?;
            let y = json_i64(val, "y").ok_or("move missing y")?;
            ParsedGuiAction::Move {
                x: scale_coord(x, screen_w, norm),
                y: scale_coord(y, screen_h, norm),
            }
        }
        "drag" => {
            let x = json_i64(val, "x").ok_or("drag missing x")?;
            let y = json_i64(val, "y").ok_or("drag missing y")?;
            let to_x = json_i64(val, "to_x").ok_or("drag missing to_x")?;
            let to_y = json_i64(val, "to_y").ok_or("drag missing to_y")?;
            ParsedGuiAction::Drag {
                x: scale_coord(x, screen_w, norm),
                y: scale_coord(y, screen_h, norm),
                to_x: scale_coord(to_x, screen_w, norm),
                to_y: scale_coord(to_y, screen_h, norm),
            }
        }
        "type_text" | "type" => {
            let text = json_param(val, "text")
                .or_else(|| json_param(val, "content"))
                .and_then(Value::as_str)
                .ok_or("type_text missing text")?
                .to_string();
            ParsedGuiAction::TypeText { text }
        }
        "key_press" | "hotkey" => {
            let keys = if let Some(arr) = json_param(val, "keys").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            } else if let Some(k) = json_param(val, "key")
                .or_else(|| json_param(val, "keys"))
                .and_then(Value::as_str)
            {
                k.split(['+', ' '])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            } else {
                return Err("key_press missing 'key' or 'keys'".to_string());
            };
            ParsedGuiAction::KeyPress { keys }
        }
        "scroll" => {
            let x = json_i64(val, "x").map(|v| scale_coord(v, screen_w, norm));
            let y = json_i64(val, "y").map(|v| scale_coord(v, screen_h, norm));
            let delta_y = json_i64(val, "delta_y").unwrap_or(-3);
            ParsedGuiAction::Scroll { x, y, delta_y }
        }
        "wait" => {
            let ms = json_i64(val, "ms").unwrap_or(500).clamp(50, 5000) as u64;
            ParsedGuiAction::Wait { ms }
        }
        "sequence" | "plan" | "batch" => {
            let raw_steps = json_param(val, "steps")
                .or_else(|| json_param(val, "actions"))
                .and_then(Value::as_array)
                .ok_or("sequence missing 'steps'")?;
            if raw_steps.is_empty() {
                return Err("sequence 'steps' must not be empty".to_string());
            }
            let mut normalized_steps =
                Vec::with_capacity(raw_steps.len().min(MAX_PLANNED_BATCH_STEPS));
            for step in raw_steps.iter().take(MAX_PLANNED_BATCH_STEPS) {
                let mut step_val = step.clone();
                if norm {
                    if let Some(obj) = step_val.as_object_mut() {
                        obj.entry("coord_space".to_string())
                            .or_insert_with(|| json!("normalized_1000"));
                    }
                }
                let parsed_sub = parse_json_step(&step_val, screen_w, screen_h)?;
                normalized_steps.push(parsed_action_to_desktop_step(&parsed_sub.action));
            }
            ParsedGuiAction::Sequence {
                steps: normalized_steps,
            }
        }
        "done" | "finished" => {
            let summary = json_param(val, "summary")
                .or_else(|| json_param(val, "content"))
                .and_then(Value::as_str)
                .unwrap_or("Goal completed")
                .to_string();
            ParsedGuiAction::Done { summary }
        }
        "needs_confirmation" => {
            let reason = json_param(val, "reason")
                .and_then(Value::as_str)
                .unwrap_or("Destructive action requires confirmation")
                .to_string();
            let proposed = json_param(val, "proposed_action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            ParsedGuiAction::NeedsConfirmation {
                reason,
                proposed_action: proposed,
            }
        }
        other => return Err(format!("unsupported gui_agent JSON action '{other}'")),
    };

    Ok(ParsedModelStep { thought, action })
}

fn parsed_action_to_desktop_step(action: &ParsedGuiAction) -> Value {
    match action {
        ParsedGuiAction::Click {
            x,
            y,
            button,
            count,
        } => json!({ "action": "click", "x": x, "y": y, "button": button, "count": count }),
        ParsedGuiAction::Move { x, y } => json!({ "action": "move", "x": x, "y": y }),
        ParsedGuiAction::Drag { x, y, to_x, to_y } => {
            json!({ "action": "drag", "x": x, "y": y, "to_x": to_x, "to_y": to_y })
        }
        ParsedGuiAction::TypeText { text } => json!({ "action": "type_text", "text": text }),
        ParsedGuiAction::KeyPress { keys } => json!({ "action": "key_press", "keys": keys }),
        ParsedGuiAction::Scroll { x, y, delta_y } => {
            let mut v = json!({ "action": "scroll", "delta_y": delta_y });
            if let (Some(cx), Some(cy)) = (x, y) {
                v["x"] = json!(cx);
                v["y"] = json!(cy);
            }
            v
        }
        ParsedGuiAction::Wait { ms } => json!({ "action": "wait", "ms": ms }),
        ParsedGuiAction::Sequence { steps } => json!({ "action": "sequence", "steps": steps }),
        ParsedGuiAction::Done { summary } => json!({ "action": "done", "summary": summary }),
        ParsedGuiAction::NeedsConfirmation {
            reason,
            proposed_action,
        } => json!({
            "action": "needs_confirmation",
            "reason": reason,
            "proposed_action": proposed_action
        }),
    }
}

fn parse_ui_tars_step(raw: &str, screen_w: i64, screen_h: i64) -> Result<ParsedModelStep, String> {
    let mut thought = None;
    let mut action_line = raw;
    for line in raw.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Thought:") {
            thought = Some(rest.trim().to_string());
        } else if let Some(rest) = l.strip_prefix("Action:") {
            action_line = rest.trim();
        }
    }

    let lower = action_line.to_ascii_lowercase();
    if lower.starts_with("finished(") {
        let summary = extract_quoted_arg(action_line, "content")
            .unwrap_or_else(|| "Goal completed".to_string());
        return Ok(ParsedModelStep {
            thought,
            action: ParsedGuiAction::Done { summary },
        });
    }
    if lower.starts_with("click(")
        || lower.starts_with("left_double(")
        || lower.starts_with("right_single(")
    {
        let (rx, ry) = extract_box_point(action_line)
            .ok_or_else(|| format!("could not parse UI-TARS coordinates from '{action_line}'"))?;
        let norm = rx <= 1000 && ry <= 1000 && (screen_w > 1000 || screen_h > 1000);
        let button = if lower.starts_with("right_single(") {
            "right"
        } else {
            "left"
        };
        let count = if lower.starts_with("left_double(") {
            2
        } else {
            1
        };
        return Ok(ParsedModelStep {
            thought,
            action: ParsedGuiAction::Click {
                x: scale_coord(rx, screen_w, norm),
                y: scale_coord(ry, screen_h, norm),
                button: button.to_string(),
                count,
            },
        });
    }
    if lower.starts_with("type(") {
        let text = extract_quoted_arg(action_line, "content")
            .ok_or_else(|| format!("could not parse UI-TARS type content from '{action_line}'"))?;
        return Ok(ParsedModelStep {
            thought,
            action: ParsedGuiAction::TypeText { text },
        });
    }
    if lower.starts_with("hotkey(") {
        let key = extract_quoted_arg(action_line, "key")
            .ok_or_else(|| format!("could not parse UI-TARS hotkey from '{action_line}'"))?;
        let keys = key
            .split(['+', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        return Ok(ParsedModelStep {
            thought,
            action: ParsedGuiAction::KeyPress { keys },
        });
    }
    if lower.starts_with("wait(") {
        return Ok(ParsedModelStep {
            thought,
            action: ParsedGuiAction::Wait { ms: 1000 },
        });
    }

    Err(format!(
        "could not parse GUI action from model output: {}",
        raw.chars().take(160).collect::<String>()
    ))
}

fn extract_box_point(line: &str) -> Option<(i64, i64)> {
    let start = line.find('(')?;
    let inner = &line[start + 1..];
    let p_start = inner.find('(')?;
    let p_end = inner[p_start + 1..].find(')')?;
    let coords = &inner[p_start + 1..p_start + 1 + p_end];
    let nums: Vec<i64> = coords
        .split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f64>().ok().map(|f| f.round() as i64))
        .collect();
    match nums.as_slice() {
        [x, y] => Some((*x, *y)),
        [x1, y1, x2, y2] => Some(((x1 + x2) / 2, (y1 + y2) / 2)),
        _ => None,
    }
}

fn extract_quoted_arg(line: &str, key: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        let needle = format!("{key}={quote}");
        if let Some(pos) = line.find(&needle) {
            let rest = &line[pos + needle.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// MCP Tool Definition & Execution Loop
// ---------------------------------------------------------------------------

pub fn gui_agent_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "gui_agent",
        description: "Delegate a visual desktop GUI task to the desktop grounding agent. Supports fast_native (0 MB RAM UIA + WinRT OCR + @s<rev>:e<idx> refs, escalating unresolved visual targets with status='needs_vision_from_planner') and two vision execution schemes: (1) Classic Screenshot + Multi-Step Planning (HTTP Vision API / Local GGUF: plans up to 16 moves per screenshot via action='sequence'), and (2) Live Video Stream (Gemini Live Bidi / GPT Realtime WebSocket: continuous background screen stream with zero turn-based screenshot overhead, where the model emits coordinates/actions directly in real time until done). Supports mode='observe', mode='locate', mode='zoom' (400x260 @ 2.0x), mode='act', and mode='plan'.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Natural-language visual task or target element description. Required for mode='act', 'locate', and 'observe' (unless 'ref' is provided); optional for mode='plan' and mode='zoom'."
                },
                "mode": {
                    "type": "string",
                    "enum": ["act", "locate", "observe", "zoom", "plan"],
                    "default": "act",
                    "description": "'act' runs the full local/vision loop (or clicks a snapshot 'ref' directly), 'locate' returns coordinates without clicking, 'observe' returns skeleton UIA tree with @s<rev>:e<idx> refs + 1280x720 ruler screenshot + monitor metadata, 'zoom' returns a 400x260 @ 2.0x GDI crop centered on (x, y) with preserved physical coordinate ruler, 'plan' executes a speculative multi-step plan with fast local post-condition verification."
                },
                "ref": {
                    "type": "string",
                    "description": "Snapshot-scoped UIA ref (e.g. '@s1:e4') from a prior 'observe' call. Strictly separated from pixel coordinates; outdated revisions fail fast with status='stale_ref'."
                },
                "x": {
                    "type": "integer",
                    "description": "Physical pixel X coordinate (used by mode='zoom'). Supports negative multi-monitor coordinates."
                },
                "y": {
                    "type": "integer",
                    "description": "Physical pixel Y coordinate (used by mode='zoom'). Supports negative multi-monitor coordinates."
                },
                "steps": {
                    "type": "array",
                    "description": "Ordered semantic steps for mode='plan' (actions: focus_or_launch, click, key_press, type_text, wait; optional expect_window / expect_uia / expect_ocr post-conditions).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "description": "Step action: 'focus_or_launch', 'focus_window', 'launch', 'click', 'key_press', 'type_text', or 'wait'."
                            },
                            "query": {
                                "type": "string",
                                "description": "Target UI element text/label for 'click'."
                            },
                            "goal": {
                                "type": "string",
                                "description": "Alternative natural-language target description for 'click'."
                            },
                            "control_type": {
                                "type": "string",
                                "description": "Optional UIA control type filter (e.g. 'Button', 'Edit', 'TabItem')."
                            },
                            "button": {
                                "type": "string",
                                "description": "Mouse button for 'click' ('left', 'right', 'middle'; default 'left')."
                            },
                            "count": {
                                "type": "integer",
                                "description": "Click count (1..=3; default 1)."
                            },
                            "allow_ocr": {
                                "type": "boolean",
                                "description": "Allow Tier-1 OCR fallback if UIA does not match (default true)."
                            },
                            "allow_neural": {
                                "type": "boolean",
                                "description": "Allow Tier-1.5 neural icon grounding fallback (default false)."
                            },
                            "keys": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Key combination for 'key_press' (e.g. ['ctrl', 'l'])."
                            },
                            "text": {
                                "type": "string",
                                "description": "Text to type for 'type_text'."
                            },
                            "ms": {
                                "type": "integer",
                                "description": "Sleep duration in milliseconds for 'wait' (capped at 10000)."
                            },
                            "timeout_ms": {
                                "type": "integer",
                                "description": "Max milliseconds to wait for target/window (default 3000, max 15000)."
                            },
                            "verify_timeout_ms": {
                                "type": "integer",
                                "description": "Max milliseconds to poll post-conditions (default 3500, max 15000)."
                            },
                            "window": {
                                "type": "string",
                                "description": "Window title substring to focus or scope UIA lookups."
                            },
                            "process": {
                                "type": "string",
                                "description": "Process executable substring for 'focus_or_launch'."
                            },
                            "command": {
                                "type": "string",
                                "description": "Executable/command to launch if no matching window is open."
                            },
                            "args": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Command-line arguments passed when launching 'command'."
                            },
                            "expect_window": {
                                "type": "string",
                                "description": "Post-condition: active window title must contain this substring."
                            },
                            "expect_uia": {
                                "type": "string",
                                "description": "Post-condition: UIA element matching this query must be visible."
                            },
                            "expect_ocr": {
                                "type": "string",
                                "description": "Post-condition: visible OCR text matching this query must appear."
                            },
                            "expect_text": {
                                "type": "string",
                                "description": "Post-condition: expected visible text after the step."
                            },
                            "expect_gone": {
                                "type": "string",
                                "description": "Post-condition: expected element/text to disappear after the step."
                            }
                        },
                        "required": ["action"]
                    }
                },
                "max_steps": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 30,
                    "description": "Maximum local perceive-act iterations (default from GUI Agent config, up to 30)."
                },
                "window": {
                    "type": "string",
                    "description": "Optional window title hint to prioritize in UI Automation tree context or background targeting."
                },
                "background": {
                    "type": "boolean",
                    "description": "Execute clicks/typing in the background without stealing foreground focus or moving the user's cursor (uses UIA patterns -> CDP -> Win32 PostMessage)."
                },
                "allow_brief_focus": {
                    "type": "boolean",
                    "description": "When background=true and the target window ignores background messages, allow a brief (<150ms) foreground focus+restore fallback."
                },
                "cdp_port": {
                    "type": "integer",
                    "description": "Optional Chrome DevTools Protocol port (e.g. 9222) for background browser automation."
                },
                "confirm_destructive": {
                    "type": "boolean",
                    "description": "Pause and return needs_confirmation before irreversible actions (default true)."
                }
            }
        }),
    }]
}

/// Dedicated priority MCP tool exposed only when GUI Agent is enabled with a
/// verified Live Vision WebSocket API model (Gemini Live Bidi / GPT Realtime).
pub fn gui_live_navigate_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "gui_live_navigate",
        description: "Navigate and operate the desktop in real time via the connected Live Vision WebSocket model (Gemini Live Bidi / GPT Realtime). Streams the live screen with an overlaid 0..1000 coordinate grid directly to the model and executes clicks, typing, scrolling, and multi-step navigation without manual screenshot-and-plan round-trips.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Natural-language visual desktop navigation task or target element description."
                },
                "mode": {
                    "type": "string",
                    "enum": ["act", "locate", "observe"],
                    "default": "act",
                    "description": "'act' navigates and executes actions in real time until the goal is visibly achieved on screen, 'locate' finds target coordinates without clicking, 'observe' inspects and describes the live screen."
                },
                "max_steps": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 30,
                    "description": "Maximum live perception-action steps (default from GUI Agent config, up to 30)."
                },
                "window": {
                    "type": "string",
                    "description": "Optional window title hint to prioritize."
                },
                "confirm_destructive": {
                    "type": "boolean",
                    "description": "Pause and return needs_confirmation before irreversible actions (default from GUI Agent config, typically true)."
                }
            },
            "required": ["goal"]
        }),
    }]
}

struct VisionEndpoint {
    url: String,
    model: String,
    api_key: Option<String>,
    extra_headers: BTreeMap<String, String>,
}

/// Resolve active OpenAI-compatible vision endpoint.
fn resolve_vision_endpoint(cfg: &GuiAgentConfig) -> Result<VisionEndpoint, String> {
    match cfg.backend {
        GuiAgentBackend::FastNative => Err(
            "FAST_NATIVE_NO_VLM: GUI Agent is running in fast_native (0 MB RAM) mode; escalate visual grounding to the outer planner.".to_string(),
        ),
        GuiAgentBackend::Api => {
            if cfg.api.base_url.trim().is_empty() || cfg.api.model.trim().is_empty() {
                return Err("GUI Agent API backend is missing base_url or model".to_string());
            }
            if cfg.api.uses_live_stream() && live_health_snapshot().fallback_active {
                return Err(
                    "FAST_NATIVE_NO_VLM: Live API model is unavailable; automatically using standard screenshot/plan mode.".to_string(),
                );
            }
            let base = cfg.api.base_url.trim().trim_end_matches('/');
            let url = if base.ends_with("/chat/completions") {
                base.to_string()
            } else {
                format!("{base}/chat/completions")
            };
            Ok(VisionEndpoint {
                url,
                model: cfg.api.model.clone(),
                api_key: cfg.api.api_key.clone(),
                extra_headers: cfg.api.extra_headers.clone(),
            })
        }
        GuiAgentBackend::LocalHf => {
            let base = ensure_local_runtime_started(cfg)?;
            Ok(VisionEndpoint {
                url: format!("{base}/chat/completions"),
                model: cfg.local.gguf_file.clone(),
                api_key: None,
                extra_headers: BTreeMap::new(),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn call_vision_model(
    url: &str,
    model: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    system_prompt: &str,
    user_text: &str,
    image_b64_jpeg: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("vision HTTP client error: {e}"))?;

    let payload = json!({
        "model": model,
        "temperature": 0.0,
        "max_tokens": max_tokens,
        "messages": [
            { "role": "system", "content": system_prompt },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": user_text },
                    {
                        "type": "image_url",
                        "image_url": { "url": format!("data:image/jpeg;base64,{image_b64_jpeg}") }
                    }
                ]
            }
        ]
    });

    let mut req = client.post(url).json(&payload);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    for (k, v) in extra_headers {
        req = req.header(k, v);
    }

    let resp = req
        .send()
        .map_err(|e| format!("vision API request failed ({url}): {e}"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .map_err(|e| format!("vision API returned invalid JSON (HTTP {status}): {e}"))?;
    if !status.is_success() {
        return Err(format!("vision API HTTP {status}: {body}"));
    }
    body.pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("vision API response missing choices[0].message.content: {body}"))
}

/// Fast in-memory screen capture -> Triangle downscale -> JPEG base64 (zero disk I/O).
/// Fast in-memory screen capture -> Triangle downscale -> JPEG base64 (zero disk I/O).
/// Returns `(base64_jpeg, desktop_width, desktop_height)` in the EXACT coordinate space
/// expected by `desktop_input` (`virtual_desktop_bounds()`), eliminating HiDPI drift.
fn capture_frame_jpeg(
    _policy: &NodePolicy,
    max_side: u32,
    quality: u32,
) -> Result<(String, i64, i64), String> {
    let raw_img = crate::screen_stream::capture_fast_frame()
        .map(|f| f.image)
        .or_else(|_| media::capture_primary_screen_image())?;
    let bounds = crate::gui_safety::virtual_desktop_bounds();
    let desk_w = bounds.width.max(1) as i64;
    let desk_h = bounds.height.max(1) as i64;
    let capped = crate::gui_vision_overlay::cap_to_bounds(&raw_img, max_side, max_side);
    let jpeg_bytes = encode_dynamic_image_jpeg(&capped, quality.clamp(30, 95) as u8)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
    Ok((b64, desk_w, desk_h))
}

/// Capture primary screen in memory, cap to <= 1280x720, wrap with external zero-occlusion
/// coordinate ruler (aligned 1:1 with `virtual_desktop_bounds()`), and encode to JPEG base64.
fn capture_ruled_frame_jpeg(
    quality: u8,
) -> Result<(image::DynamicImage, String, i64, i64), String> {
    let raw_img = crate::screen_stream::capture_fast_frame()
        .map(|f| f.image)
        .or_else(|_| media::capture_primary_screen_image())?;
    let bounds = crate::gui_safety::virtual_desktop_bounds();
    let desk_w = bounds.width.max(1) as u32;
    let desk_h = bounds.height.max(1) as u32;
    let capped = crate::gui_vision_overlay::cap_for_vlm(&raw_img);
    let region = crate::gui_vision_overlay::PhysicalRegion {
        origin_x: bounds.left,
        origin_y: bounds.top,
        width_px: desk_w,
        height_px: desk_h,
    };
    let ruled = crate::gui_vision_overlay::add_external_coordinate_ruler(&capped, region);
    let jpeg_bytes = encode_dynamic_image_jpeg(&ruled, quality)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
    Ok((raw_img, b64, desk_w as i64, desk_h as i64))
}

fn encode_dynamic_image_jpeg(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(out)
}

fn save_temp_gui_image(prefix: &str, bytes: &[u8], ext: &str) -> Result<String, String> {
    let dir = std::env::temp_dir().join("rhm-gui-agent");
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create temp gui dir: {e}"))?;
    let name = format!("{prefix}_{}.{ext}", uuid::Uuid::new_v4().simple());
    let path = dir.join(name);
    fs::write(&path, bytes).map_err(|e| format!("failed to write temp gui image: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

fn run_zoom_mode(args: &Value) -> Result<Value, String> {
    let x = args
        .get("x")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
        .ok_or("gui_agent mode='zoom' requires integer 'x'")? as i32;
    let y = args
        .get("y")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
        .ok_or("gui_agent mode='zoom' requires integer 'y'")? as i32;

    let bounds = crate::gui_safety::virtual_desktop_bounds();
    let half_w = (crate::gui_vision_overlay::ZOOM_CROP_WIDTH / 2) as i32;
    let half_h = (crate::gui_vision_overlay::ZOOM_CROP_HEIGHT / 2) as i32;
    let crop_x = (x - half_w).clamp(
        bounds.left,
        (bounds.left + bounds.width - crate::gui_vision_overlay::ZOOM_CROP_WIDTH as i32)
            .max(bounds.left),
    );
    let crop_y = (y - half_h).clamp(
        bounds.top,
        (bounds.top + bounds.height - crate::gui_vision_overlay::ZOOM_CROP_HEIGHT as i32)
            .max(bounds.top),
    );

    let t0 = Instant::now();
    let region_img = media::capture_region_image(
        crop_x,
        crop_y,
        crate::gui_vision_overlay::ZOOM_CROP_WIDTH,
        crate::gui_vision_overlay::ZOOM_CROP_HEIGHT,
    )?;
    let (zoomed, meta) =
        crate::gui_vision_overlay::build_center_zoom(&region_img, crop_x, crop_y, x, y);
    let jpeg_bytes = encode_dynamic_image_jpeg(&zoomed, 85)?;
    let screenshot_path = save_temp_gui_image("zoom", &jpeg_bytes, "jpg")?;
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let monitor_id = crate::gui_safety::monitor_for_point(x, y);

    Ok(json!({
        "ok": true,
        "mode": "zoom",
        "status": "completed",
        "backend_used": "fast_native",
        "steps_taken": 0,
        "elapsed_ms": elapsed_ms,
        "coordinates": {
            "x": x,
            "y": y,
            "monitor_id": monitor_id,
        },
        "crop_region": meta.crop_region,
        "scale": meta.scale,
        "output_width": meta.output_width,
        "output_height": meta.output_height,
        "ruler_margin_px": meta.ruler_margin_px,
        "screenshot_path": screenshot_path,
        "summary": format!(
            "Captured {}x{} @ {}x center-zoom around ({x}, {y}) with physical coordinate ruler in {elapsed_ms}ms",
            meta.crop_region.width_px, meta.crop_region.height_px, meta.scale
        ),
    }))
}

/// Fast in-memory screen capture -> Triangle downscale -> borderless 0..1000 coordinate grid
/// with bold 2x-scaled labels + optional red '+' crosshair at `last_click_norm` -> JPEG base64.
/// Returns `(base64_jpeg, desktop_width, desktop_height)` in `virtual_desktop_bounds()` space.
fn capture_live_grid_frame_jpeg(
    max_w: u32,
    max_h: u32,
    quality: u8,
    last_click_norm: Option<(i32, i32)>,
) -> Result<(String, i64, i64), String> {
    let (b64, desk_w, desk_h, _) =
        capture_live_grid_frame_with_ocr(max_w, max_h, quality, last_click_norm, false, false, "")?;
    Ok((b64, desk_w, desk_h))
}

/// Encode an already-captured screen image into a gridded 0..1000 JPEG base64 frame,
/// optionally running fast in-memory WinRT OCR before drawing the grid.
#[allow(clippy::too_many_arguments)]
fn encode_live_grid_frame_with_ocr(
    raw_img: &image::DynamicImage,
    max_w: u32,
    max_h: u32,
    quality: u8,
    last_click_norm: Option<(i32, i32)>,
    with_ocr: bool,
    prefer_cyrillic: bool,
    goal: &str,
) -> Result<(String, i64, i64, Option<String>), String> {
    let bounds = crate::gui_safety::virtual_desktop_bounds();
    let desk_w = bounds.width.max(1) as i64;
    let desk_h = bounds.height.max(1) as i64;
    let scaled = crate::gui_vision_overlay::cap_to_bounds(raw_img, max_w, max_h);
    let ocr_anchors = if with_ocr {
        let lines =
            crate::ocr_grounding::extract_ocr_lines_norm1000(&scaled, 45, prefer_cyrillic, goal);
        if lines.is_empty() {
            None
        } else {
            Some(
                lines
                    .into_iter()
                    .map(|(t, x, y)| format!("\"{t}\"@({x},{y})"))
                    .collect::<Vec<_>>()
                    .join(" | "),
            )
        }
    } else {
        None
    };
    let gridded =
        crate::gui_vision_overlay::add_normalized_1000_live_grid(&scaled, last_click_norm);
    let jpeg_bytes = encode_dynamic_image_jpeg(&gridded, quality.clamp(35, 95))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
    Ok((b64, desk_w, desk_h, ocr_anchors))
}

/// Same as `capture_live_grid_frame_jpeg`, optionally running a fast in-memory WinRT OCR pass
/// on the clean downscaled image (BEFORE drawing the grid) to return compact `OCR(0..1000)`
/// line anchors for Qt/Web UIs (Telegram, Chrome) without taking a second screenshot.
fn capture_live_grid_frame_with_ocr(
    max_w: u32,
    max_h: u32,
    quality: u8,
    last_click_norm: Option<(i32, i32)>,
    with_ocr: bool,
    prefer_cyrillic: bool,
    goal: &str,
) -> Result<(String, i64, i64, Option<String>), String> {
    let raw_img = crate::screen_stream::capture_fast_frame()
        .map(|f| f.image)
        .or_else(|_| media::capture_primary_screen_image())?;
    encode_live_grid_frame_with_ocr(
        &raw_img,
        max_w,
        max_h,
        quality,
        last_click_norm,
        with_ocr,
        prefer_cyrillic,
        goal,
    )
}

/// Event-driven UI settle after an action: polls DXGI Desktop Duplication (falling back
/// to GDI) every 15ms up to `max_wait_ms`, returning early as soon as dirty rects or
/// a 32x18 luma fingerprint delta indicates the UI repainted and stabilized.
fn wait_for_screen_settle(
    prev_fp: Option<&crate::gui_vision_overlay::FrameFingerprint>,
    max_wait_ms: u64,
) -> Option<(
    image::DynamicImage,
    crate::gui_vision_overlay::FrameFingerprint,
    bool,
    u64,
)> {
    const POLL_MS: u64 = 15;
    const SETTLE_CONFIRM_MS: u64 = 20;
    const CHANGE_RATIO_THRESHOLD: f32 = 0.004;
    const LUMA_THRESHOLD: u8 = 8;

    let started = Instant::now();
    let deadline = started + Duration::from_millis(max_wait_ms);
    let mut latest: Option<(
        image::DynamicImage,
        crate::gui_vision_overlay::FrameFingerprint,
    )> = None;

    loop {
        thread::sleep(Duration::from_millis(POLL_MS));
        let captured = crate::screen_stream::capture_fast_frame_meta()
            .ok()
            .or_else(|| {
                media::capture_primary_screen_image().ok().map(|image| {
                    crate::screen_stream::CapturedFrame {
                        image,
                        unchanged: false,
                        dirty_rects_count: 0,
                        elapsed_ms: 0,
                        backend: "gdi_fallback",
                    }
                })
            });
        if let Some(frame) = captured {
            let fp = crate::gui_vision_overlay::compute_frame_fingerprint(&frame.image);
            let fp_changed = prev_fp.is_some_and(|prev| {
                crate::gui_vision_overlay::fingerprint_diff_ratio(prev, &fp, LUMA_THRESHOLD)
                    >= CHANGE_RATIO_THRESHOLD
            });
            let dxgi_changed =
                frame.backend == "dxgi" && !frame.unchanged && frame.dirty_rects_count > 0;
            let changed = fp_changed || dxgi_changed;
            latest = Some((frame.image, fp));
            if changed {
                if Instant::now() + Duration::from_millis(SETTLE_CONFIRM_MS) < deadline {
                    thread::sleep(Duration::from_millis(SETTLE_CONFIRM_MS));
                    if let Ok(settled) = crate::screen_stream::capture_fast_frame_meta() {
                        let settled_fp =
                            crate::gui_vision_overlay::compute_frame_fingerprint(&settled.image);
                        return Some((
                            settled.image,
                            settled_fp,
                            true,
                            started.elapsed().as_millis() as u64,
                        ));
                    }
                }
                let (img, fp) = latest.unwrap();
                return Some((img, fp, true, started.elapsed().as_millis() as u64));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    latest.map(|(img, fp)| (img, fp, false, started.elapsed().as_millis() as u64))
}

/// Background screen video streamer for Live/Realtime models (Gemini Live / GPT Realtime).
/// Uses adaptive FPS (~4 FPS burst after actions, ~1.1 FPS idle) and 32x18 luma fingerprint
/// deduplication so static frames skip grid rendering, JPEG encoding, and WebSocket traffic.
struct LiveScreenStreamer {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    nudge: std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
    last_click: std::sync::Arc<std::sync::Mutex<Option<(i32, i32)>>>,
    last_action_at: std::sync::Arc<std::sync::Mutex<Option<Instant>>>,
    frames_sent: std::sync::Arc<AtomicU64>,
    frames_skipped: std::sync::Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LiveScreenStreamer {
    fn start(sender: crate::gui_live_ws::LiveFrameSender, idle_interval_ms: u64) -> Self {
        const BURST_INTERVAL_MS: u64 = 250;
        const BURST_WINDOW_MS: u64 = 1_200;
        const KEEPALIVE_MS: u64 = 4_000;
        const DEDUP_RATIO_THRESHOLD: f32 = 0.002;
        const DEDUP_LUMA_THRESHOLD: u8 = 8;

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nudge = std::sync::Arc::new((std::sync::Mutex::new(0u64), std::sync::Condvar::new()));
        let last_click = std::sync::Arc::new(std::sync::Mutex::new(None));
        let last_action_at = std::sync::Arc::new(std::sync::Mutex::new(Some(Instant::now())));
        let frames_sent = std::sync::Arc::new(AtomicU64::new(0));
        let frames_skipped = std::sync::Arc::new(AtomicU64::new(0));

        let stop_bg = std::sync::Arc::clone(&stop);
        let nudge_bg = std::sync::Arc::clone(&nudge);
        let click_bg = std::sync::Arc::clone(&last_click);
        let action_bg = std::sync::Arc::clone(&last_action_at);
        let sent_bg = std::sync::Arc::clone(&frames_sent);
        let skipped_bg = std::sync::Arc::clone(&frames_skipped);

        let handle = thread::spawn(move || {
            let mut last_seq = 0u64;
            let mut last_sent_fp: Option<crate::gui_vision_overlay::FrameFingerprint> = None;
            let mut last_sent_marker: Option<(i32, i32)> = None;
            let mut last_sent_at = Instant::now();
            let mut fast_capturer = crate::screen_stream::ScreenStreamCapturer::new();

            while !stop_bg.load(Ordering::Relaxed) {
                let marker = click_bg.lock().ok().and_then(|g| *g);
                let marker_changed = marker != last_sent_marker;
                let keepalive_due = last_sent_at.elapsed() >= Duration::from_millis(KEEPALIVE_MS);
                if let Ok(captured) = fast_capturer.capture() {
                    if captured.unchanged
                        && last_sent_fp.is_some()
                        && !marker_changed
                        && !keepalive_due
                    {
                        skipped_bg.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let raw_img = captured.image;
                        let fp = crate::gui_vision_overlay::compute_frame_fingerprint(&raw_img);
                        let screen_changed = last_sent_fp.as_ref().is_none_or(|prev| {
                            crate::gui_vision_overlay::fingerprint_diff_ratio(
                                prev,
                                &fp,
                                DEDUP_LUMA_THRESHOLD,
                            ) >= DEDUP_RATIO_THRESHOLD
                        });

                        if screen_changed || marker_changed || keepalive_due {
                            if let Ok((b64, _, _, _)) = encode_live_grid_frame_with_ocr(
                                &raw_img, 1024, 680, 72, marker, false, false, "",
                            ) {
                                if sender.send_video_frame(&b64, "image/jpeg").is_err() {
                                    break;
                                }
                                sent_bg.fetch_add(1, Ordering::Relaxed);
                                last_sent_fp = Some(fp);
                                last_sent_marker = marker;
                                last_sent_at = Instant::now();
                            }
                        } else {
                            skipped_bg.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let in_burst = action_bg
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(BURST_WINDOW_MS));
                let wait_ms = if in_burst {
                    BURST_INTERVAL_MS.min(idle_interval_ms)
                } else {
                    idle_interval_ms
                };
                let (lock, cvar) = &*nudge_bg;
                if let Ok(guard) = lock.lock() {
                    if *guard == last_seq {
                        let (g, _) = cvar
                            .wait_timeout(guard, Duration::from_millis(wait_ms))
                            .unwrap_or_else(|p| p.into_inner());
                        last_seq = *g;
                    } else {
                        last_seq = *guard;
                    }
                }
            }
        });

        Self {
            stop,
            nudge,
            last_click,
            last_action_at,
            frames_sent,
            frames_skipped,
            handle: Some(handle),
        }
    }

    fn set_last_click(&self, pt: Option<(i32, i32)>) {
        if let Ok(mut g) = self.last_click.lock() {
            *g = pt;
        }
    }

    fn mark_action_burst(&self) {
        if let Ok(mut g) = self.last_action_at.lock() {
            *g = Some(Instant::now());
        }
    }

    fn nudge_frame(&self) {
        let (lock, cvar) = &*self.nudge;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
    }

    fn record_sync_frame(&self) {
        self.frames_sent.fetch_add(1, Ordering::Relaxed);
    }

    fn frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Relaxed)
    }

    fn frames_skipped(&self) -> u64 {
        self.frames_skipped.load(Ordering::Relaxed)
    }
}

impl Drop for LiveScreenStreamer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.nudge_frame();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Collects a compact 1-line list of visible UIA elements in the active window, converted
/// into the exact `0..1000` normalized coordinate space matching the live visual grid.
/// Keeps Live stream accuracy at ±1px for native controls while remaining tiny and fast.
fn compact_uia_anchors_norm1000(
    policy: &NodePolicy,
    window_hint: Option<&str>,
    desk_w: i64,
    desk_h: i64,
) -> Option<String> {
    let tree = desktop_input::desktop_input(
        policy,
        &json!({ "action": "get_tree", "window": window_hint, "max_items": 35 }),
    )
    .ok()?;
    let elems = tree.get("elements").and_then(Value::as_array)?;
    let w = desk_w.max(1) as f64;
    let h = desk_h.max(1) as f64;
    let mut parts = Vec::new();
    for e in elems.iter().take(35) {
        let name = e.get("name").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() || name.chars().count() > 48 {
            continue;
        }
        let cx = e
            .get("x")
            .or_else(|| e.get("center_x"))
            .and_then(Value::as_i64);
        let cy = e
            .get("y")
            .or_else(|| e.get("center_y"))
            .and_then(Value::as_i64);
        if let (Some(x), Some(y)) = (cx, cy) {
            if x >= 0 && y >= 0 && x <= desk_w && y <= desk_h {
                let nx = ((x as f64 / w) * 1000.0).round() as i64;
                let ny = ((y as f64 / h) * 1000.0).round() as i64;
                parts.push(format!("\"{name}\"@({nx},{ny})"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

/// Scheme 2: True Realtime Live Video Stream (Gemini Live Bidi / OpenAI GPT Realtime).
/// Streams live screen frames asynchronously in the background while the main loop
/// only receives coordinate/action tool calls, executes them immediately, and replies
/// with `toolResponse` — zero synchronous screenshot-wait loops, zero UIA blocking.
#[allow(clippy::too_many_arguments)]
fn run_live_stream_agent(
    policy: &NodePolicy,
    cfg: &GuiAgentConfig,
    endpoint_url: &str,
    model: &str,
    api_key: &str,
    mode: &str,
    goal: &str,
    max_steps: u32,
    confirm_destructive: bool,
    _window_hint: Option<&str>,
) -> Result<Value, String> {
    let t_total = Instant::now();

    let system_prompt = "You are an ultra-fast Windows desktop GUI agent watching a continuous live video stream \
         of the user's screen. Do NOT wait for screenshots — the screen is streamed to you live. \
         Every video frame has a borderless 0..1000 cyan coordinate grid overlaid directly on the \
         screen with large bold yellow labels: X from 0 (left) to 1000 (right) along the top edge, \
         Y from 0 (top) to 1000 (bottom) along the left edge, and 'x,y' badges at 200/400/600/800 \
         intersections. A bright red '+' crosshair shows where your previous click landed — if a \
         click missed, immediately adjust (x, y) using the grid. \
         ALWAYS read (x, y) in 0..1000 directly from the overlaid grid and pass \
         coord_space='normalized_1000'. \
         ALWAYS respond immediately by calling the `gui_action` tool. \
         CRITICAL RULE: Emit ONE click at a time whenever opening a menu, sidebar, modal, or new \
         web page — NEVER guess coordinates of elements that are not yet visible on screen! \
         When UI/OCR anchor lists `UI(0..1000)` or `OCR(0..1000)` are provided in the prompt/result, \
         ALWAYS prefer their exact (x, y) coordinates for matching buttons, menu items, or links; \
         otherwise read (x, y) carefully from the 0..1000 visual grid. \
         Only use sequence(steps) for clicking an ALREADY-VISIBLE text box + type_text + key_press(enter). \
         NEVER call gui_action(action='done') until you VISUALLY CONFIRM on the latest frame that \
         ALL requested steps succeeded and the final target page/panel is open! \
         Available actions: click(x,y), double_click(x,y), right_click(x,y), move(x,y), \
         drag(x,y,to_x,to_y), type_text(text), key_press(keys), scroll(x?,y?,delta_y), \
         wait(ms), sequence(steps), done(summary), needs_confirmation(reason,proposed_action). \
         As soon as the goal is visibly achieved on the live screen, call gui_action(action='done', summary='...')."
        .to_string();

    let t_connect = Instant::now();
    let (mut session, mut session_reused) = crate::gui_live_ws::take_or_connect_live_session(
        endpoint_url,
        api_key,
        model,
        &system_prompt,
        Duration::from_secs(30),
    )?;
    let mut connect_ms = t_connect.elapsed().as_millis() as u64;
    let protocol_name = session.protocol().as_str().to_string();

    // Fast single-frame path for observe / locate (with borderless 0..1000 coordinate grid)
    if mode == "observe" || mode == "locate" {
        let t_enc = Instant::now();
        let (b64, fw, fh) = capture_live_grid_frame_jpeg(1024, 680, 72, None)?;
        let encode_ms = t_enc.elapsed().as_millis() as u64;
        if mode == "observe" {
            let prompt = format!(
                "Observe the screen and answer concisely via gui_action(action='done', summary='...'): {goal}"
            );
            let reply = match session.send_initial_frame(&b64, "image/jpeg", &prompt) {
                Ok(r) => r,
                Err(_) if session_reused => {
                    session.close();
                    let t_re = Instant::now();
                    session = crate::gui_live_ws::GeminiLiveSession::connect(
                        endpoint_url,
                        api_key,
                        model,
                        &system_prompt,
                        Duration::from_secs(30),
                    )?;
                    connect_ms += t_re.elapsed().as_millis() as u64;
                    session_reused = false;
                    session.send_initial_frame(&b64, "image/jpeg", &prompt)?
                }
                Err(e) => return Err(e),
            };
            let summary = reply
                .args
                .get("summary")
                .or_else(|| reply.args.get("reason"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or(reply.raw_transcript)
                .unwrap_or_else(|| reply.args.to_string());
            let mut pool_ok = true;
            if let Some(cid) = reply.call_id.as_deref().filter(|s| !s.is_empty()) {
                pool_ok = session
                    .send_tool_response_only(
                        cid,
                        "gui_action",
                        json!({"ok": true, "status": "completed"}),
                    )
                    .is_ok();
            }
            if pool_ok {
                crate::gui_live_ws::return_live_session(
                    endpoint_url,
                    model,
                    &system_prompt,
                    api_key,
                    session,
                );
            } else {
                session.close();
            }
            return Ok(json!({
                "ok": true,
                "mode": "observe",
                "execution_scheme": "live_stream",
                "protocol": protocol_name,
                "session_reused": session_reused,
                "status": "completed",
                "backend_used": "gemini_live",
                "model": model,
                "connect_ms": connect_ms,
                "encode_ms": encode_ms,
                "latency_ms": reply.latency_ms,
                "total_ms": t_total.elapsed().as_millis() as u64,
                "summary": summary,
                "screen": { "width": fw, "height": fh },
            }));
        }

        let prompt = format!(
            "Locate the UI element for: {goal}. Read (x, y) in 0..1000 from the overlaid coordinate grid, then call gui_action(action='click', x=<0..1000>, y=<0..1000>, coord_space='normalized_1000', reason='...')."
        );
        let reply = match session.send_initial_frame(&b64, "image/jpeg", &prompt) {
            Ok(r) => r,
            Err(_) if session_reused => {
                session.close();
                let t_re = Instant::now();
                session = crate::gui_live_ws::GeminiLiveSession::connect(
                    endpoint_url,
                    api_key,
                    model,
                    &system_prompt,
                    Duration::from_secs(30),
                )?;
                connect_ms += t_re.elapsed().as_millis() as u64;
                session_reused = false;
                session.send_initial_frame(&b64, "image/jpeg", &prompt)?
            }
            Err(e) => return Err(e),
        };
        let mut args_for_locate = reply.args.clone();
        if let Some(obj) = args_for_locate.as_object_mut() {
            obj.insert("coord_space".to_string(), json!("normalized_1000"));
        }
        let parsed = parse_json_step(&args_for_locate, fw, fh)?;
        let mut pool_ok = true;
        if let Some(cid) = reply.call_id.as_deref().filter(|s| !s.is_empty()) {
            pool_ok = session
                .send_tool_response_only(
                    cid,
                    "gui_action",
                    json!({"ok": true, "status": "located"}),
                )
                .is_ok();
        }
        if pool_ok {
            crate::gui_live_ws::return_live_session(
                endpoint_url,
                model,
                &system_prompt,
                api_key,
                session,
            );
        } else {
            session.close();
        }
        let (x, y) = match parsed.action {
            ParsedGuiAction::Click { x, y, .. } | ParsedGuiAction::Move { x, y } => (x, y),
            other => {
                return Err(format!(
                    "live locate expected click/move coordinates, got {other:?}"
                ));
            }
        };
        return Ok(json!({
            "ok": true,
            "mode": "locate",
            "execution_scheme": "live_stream",
            "protocol": protocol_name,
            "session_reused": session_reused,
            "status": "completed",
            "backend_used": "gemini_live",
            "grounding_source": "live_stream_ws",
            "model": model,
            "connect_ms": connect_ms,
            "encode_ms": encode_ms,
            "latency_ms": reply.latency_ms,
            "total_ms": t_total.elapsed().as_millis() as u64,
            "coordinates": {
                "x": x,
                "y": y,
                "monitor_id": crate::gui_safety::monitor_for_point(x as i32, y as i32),
            },
            "thought": parsed.thought.or_else(|| reply.args.get("reason").and_then(Value::as_str).map(ToOwned::to_owned)),
            "screen": { "width": fw, "height": fh },
        }));
    }

    // Push an immediate fresh gridded frame (with WinRT OCR + UIA anchors on step 1) and run
    // the background video streamer (~4 FPS burst / ~1.1 FPS idle) without duplicating frames
    // right before synchronous post-action pushes.
    let prefer_cyrillic = goal.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let t_init_enc = Instant::now();
    let init_raw = crate::screen_stream::capture_fast_frame()
        .map(|f| f.image)
        .or_else(|_| media::capture_primary_screen_image())?;
    let mut prev_fp = Some(crate::gui_vision_overlay::compute_frame_fingerprint(
        &init_raw,
    ));
    let (init_b64, phys_w, phys_h, init_ocr) = encode_live_grid_frame_with_ocr(
        &init_raw,
        1024,
        680,
        72,
        None,
        true,
        prefer_cyrillic,
        goal,
    )?;
    let init_encode_ms = t_init_enc.elapsed().as_millis() as u64;
    let kill_switch = crate::gui_safety::KillSwitchMonitor::start(cfg.kill_switch_enabled);

    let mut frame_sender_sync = session.clone_frame_sender();
    let mut streamer: Option<LiveScreenStreamer> = None;

    let mut history: Vec<Value> = Vec::new();
    let mut last_expected_cursor: Option<(i32, i32)> = None;
    let mut last_call_id: Option<String> = None;
    let mut last_result_summary = String::new();
    let mut prev_click_pt: Option<(i32, i32)> = None;
    let mut prev_frame_b64 = init_b64;

    for step_idx in 1..=max_steps {
        if let Some(reason) = kill_switch.check(last_expected_cursor, current_cursor(policy)) {
            let frames = streamer.as_ref().map_or(1, |s| s.frames_sent() + 1);
            drop(streamer);
            session.close();
            return Ok(json!({
                "ok": true,
                "mode": "act",
                "execution_scheme": "live_stream",
                "protocol": protocol_name,
                "status": "aborted_by_user",
                "backend_used": "gemini_live",
                "model": model,
                "steps_taken": step_idx - 1,
                "frames_streamed": frames,
                "connect_ms": connect_ms,
                "init_encode_ms": init_encode_ms,
                "total_ms": t_total.elapsed().as_millis() as u64,
                "summary": reason.message(),
                "history": history,
            }));
        }

        let reply = if step_idx == 1 {
            let mut goal_prompt = format!(
                "Goal: {goal}\nThe live screen stream with 0..1000 coordinate grid is active now. Immediately emit gui_action calls with 0..1000 coordinates (coord_space='normalized_1000') until the goal is complete, then call gui_action(action='done', summary='...')."
            );
            if confirm_destructive {
                goal_prompt.push_str(
                    "\nBefore financial transactions, deleting data, sending messages, or accepting legal terms, call gui_action(action='needs_confirmation', reason='...', proposed_action='...').",
                );
            }
            if let Some(anchors) =
                compact_uia_anchors_norm1000(policy, _window_hint, phys_w, phys_h)
            {
                goal_prompt.push_str("\nUI(0..1000): ");
                goal_prompt.push_str(&anchors);
            }
            if let Some(ref ocr) = init_ocr {
                goal_prompt.push_str("\nOCR(0..1000): ");
                goal_prompt.push_str(ocr);
            }
            let first_attempt =
                session.send_initial_frame(&prev_frame_b64, "image/jpeg", &goal_prompt);
            let r = match first_attempt {
                Ok(r) => r,
                Err(_) if session_reused => {
                    session.close();
                    let t_re = Instant::now();
                    session = crate::gui_live_ws::GeminiLiveSession::connect(
                        endpoint_url,
                        api_key,
                        model,
                        &system_prompt,
                        Duration::from_secs(30),
                    )?;
                    connect_ms += t_re.elapsed().as_millis() as u64;
                    session_reused = false;
                    frame_sender_sync = session.clone_frame_sender();
                    session.send_initial_frame(&prev_frame_b64, "image/jpeg", &goal_prompt)?
                }
                Err(e) => return Err(e),
            };
            streamer = Some(LiveScreenStreamer::start(session.clone_frame_sender(), 900));
            r
        } else {
            session.send_tool_result_only(last_call_id.as_deref(), &last_result_summary)?
        };
        last_call_id = reply.call_id.clone();

        // Force normalized_1000 because the live stream overlays a borderless 0..1000 grid.
        let mut args_for_parse = reply.args.clone();
        if let Some(obj) = args_for_parse.as_object_mut() {
            obj.insert("coord_space".to_string(), json!("normalized_1000"));
        }

        let parsed = parse_json_step(&args_for_parse, phys_w, phys_h)?;
        match &parsed.action {
            ParsedGuiAction::Done { summary } => {
                let frames = streamer.as_ref().map_or(1, |s| s.frames_sent() + 1);
                let skipped = streamer.as_ref().map_or(0, |s| s.frames_skipped());
                drop(streamer);
                let mut pool_ok = true;
                if let Some(cid) = last_call_id.as_deref().filter(|s| !s.is_empty()) {
                    pool_ok = session
                        .send_tool_response_only(
                            cid,
                            "gui_action",
                            json!({"ok": true, "status": "completed"}),
                        )
                        .is_ok();
                }
                if pool_ok {
                    crate::gui_live_ws::return_live_session(
                        endpoint_url,
                        model,
                        &system_prompt,
                        api_key,
                        session,
                    );
                } else {
                    session.close();
                }
                return Ok(json!({
                    "ok": true,
                    "mode": "act",
                    "execution_scheme": "live_stream",
                    "protocol": protocol_name,
                    "session_reused": session_reused,
                    "status": "completed",
                    "backend_used": "gemini_live",
                    "model": model,
                    "steps_taken": step_idx,
                    "frames_streamed": frames,
                    "frames_skipped": skipped,
                    "connect_ms": connect_ms,
                    "init_encode_ms": init_encode_ms,
                    "total_ms": t_total.elapsed().as_millis() as u64,
                    "summary": summary,
                    "history": history,
                }));
            }
            ParsedGuiAction::NeedsConfirmation {
                reason,
                proposed_action,
            } => {
                let frames = streamer.as_ref().map_or(1, |s| s.frames_sent() + 1);
                drop(streamer);
                session.close();
                return Ok(json!({
                    "ok": true,
                    "mode": "act",
                    "execution_scheme": "live_stream",
                    "protocol": protocol_name,
                    "status": "needs_confirmation",
                    "backend_used": "gemini_live",
                    "model": model,
                    "steps_taken": step_idx,
                    "frames_streamed": frames,
                    "connect_ms": connect_ms,
                    "init_encode_ms": init_encode_ms,
                    "total_ms": t_total.elapsed().as_millis() as u64,
                    "reason": reason,
                    "proposed_action": proposed_action,
                    "history": history,
                }));
            }
            _ => {
                let click_norm = match &parsed.action {
                    ParsedGuiAction::Click { x, y, .. } | ParsedGuiAction::Move { x, y } => Some((
                        ((*x as f64 / phys_w.max(1) as f64) * 1000.0).round() as i32,
                        ((*y as f64 / phys_h.max(1) as f64) * 1000.0).round() as i32,
                    )),
                    ParsedGuiAction::Drag { to_x, to_y, .. } => Some((
                        ((*to_x as f64 / phys_w.max(1) as f64) * 1000.0).round() as i32,
                        ((*to_y as f64 / phys_h.max(1) as f64) * 1000.0).round() as i32,
                    )),
                    _ => None,
                };
                let t_exec = Instant::now();
                let exec_res = execute_parsed_action_with_kill_switch(
                    policy,
                    &parsed.action,
                    &kill_switch,
                    &mut last_expected_cursor,
                )?;
                let exec_ms = t_exec.elapsed().as_millis() as u64;
                if let Some(ref s) = streamer {
                    s.set_last_click(click_norm);
                    s.mark_action_burst();
                }
                let ok_flag = exec_res.get("ok").and_then(Value::as_bool).unwrap_or(true);
                last_result_summary = format!("{:?} -> ok={ok_flag}", parsed.action);
                let repeated_click = match (prev_click_pt, click_norm) {
                    (Some((px, py)), Some((cx, cy))) => {
                        (px - cx).abs() <= 10 && (py - cy).abs() <= 10
                    }
                    _ => false,
                };
                prev_click_pt = click_norm;

                // Event-driven UI settle via DXGI dirty rects / 32x18 luma delta (~35ms typical)
                // and fast post-action encode without redundant sync OCR/UIA on the hot path.
                let mut frame_unchanged = false;
                let mut fresh_ocr: Option<String> = None;
                let mut settle_ms: u64 = 0;
                let mut encode_ms: u64 = 0;
                if let Some((settled_img, settled_fp, changed, elapsed)) =
                    wait_for_screen_settle(prev_fp.as_ref(), 200)
                {
                    settle_ms = elapsed;
                    prev_fp = Some(settled_fp);
                    let t_enc = Instant::now();
                    let need_recovery_ocr = repeated_click || !changed;
                    if let Ok((fresh_b64, _, _, ocr_opt)) = encode_live_grid_frame_with_ocr(
                        &settled_img,
                        1024,
                        680,
                        72,
                        click_norm,
                        need_recovery_ocr,
                        prefer_cyrillic,
                        goal,
                    ) {
                        encode_ms = t_enc.elapsed().as_millis() as u64;
                        fresh_ocr = ocr_opt;
                        frame_unchanged = !changed && fresh_b64 == prev_frame_b64;
                        prev_frame_b64 = fresh_b64.clone();
                        if frame_sender_sync
                            .send_video_frame(&fresh_b64, "image/jpeg")
                            .is_ok()
                        {
                            if let Some(ref s) = streamer {
                                s.record_sync_frame();
                            }
                        }
                    }
                }
                history.push(json!({
                    "step": step_idx,
                    "action": format!("{:?}", parsed.action),
                    "latency_ms": reply.latency_ms,
                    "exec_ms": exec_ms,
                    "settle_ms": settle_ms,
                    "encode_ms": encode_ms,
                    "ok": ok_flag,
                }));
                if repeated_click || frame_unchanged {
                    last_result_summary.push_str(
                        " | WARNING: previous click repeated or screen did not change! Look at the red '+' crosshair on the latest frame and pick DIFFERENT coordinates or a keyboard shortcut (e.g. Ctrl+L for address bar, Alt+Left for Back).",
                    );
                    if let Some(anchors) =
                        compact_uia_anchors_norm1000(policy, _window_hint, phys_w, phys_h)
                    {
                        last_result_summary.push_str(" | UI(0..1000): ");
                        last_result_summary.push_str(&anchors);
                    }
                    if let Some(ocr) = fresh_ocr {
                        last_result_summary.push_str(" | OCR(0..1000): ");
                        last_result_summary.push_str(&ocr);
                    }
                }
            }
        }
    }

    let frames = streamer.as_ref().map_or(1, |s| s.frames_sent() + 1);
    let skipped = streamer.as_ref().map_or(0, |s| s.frames_skipped());
    drop(streamer);
    session.close();
    Ok(json!({
        "ok": true,
        "mode": "act",
        "execution_scheme": "live_stream",
        "protocol": protocol_name,
        "status": "max_steps_reached",
        "backend_used": "gemini_live",
        "model": model,
        "steps_taken": max_steps,
        "frames_streamed": frames,
        "frames_skipped": skipped,
        "total_ms": t_total.elapsed().as_millis() as u64,
        "summary": "Reached max_steps before Live model reported completion.",
        "history": history,
    }))
}

fn current_cursor(policy: &NodePolicy) -> Option<(i32, i32)> {
    if let Some(pos) = crate::gui_safety::physical_cursor_pos() {
        return Some(pos);
    }
    let res = desktop_input::desktop_input(policy, &json!({ "action": "get_cursor" })).ok()?;
    let x = res.get("x").and_then(Value::as_i64)? as i32;
    let y = res.get("y").and_then(Value::as_i64)? as i32;
    Some((x, y))
}

fn execute_parsed_action_with_kill_switch(
    policy: &NodePolicy,
    action: &ParsedGuiAction,
    kill_switch: &crate::gui_safety::KillSwitchMonitor,
    last_expected_cursor: &mut Option<(i32, i32)>,
) -> Result<Value, String> {
    if let ParsedGuiAction::Sequence { steps } = action {
        let mut results = Vec::with_capacity(steps.len());
        for (idx, step) in steps.iter().take(MAX_PLANNED_BATCH_STEPS).enumerate() {
            if let Some(reason) = kill_switch.check(*last_expected_cursor, current_cursor(policy)) {
                return Err(format!("ABORTED_BY_USER: {}", reason.message()));
            }
            let res = desktop_input::desktop_input(policy, step)?;
            *last_expected_cursor = current_cursor(policy);
            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(true);
            results.push(res);
            if !ok {
                return Ok(json!({
                    "ok": false,
                    "completed_steps": idx,
                    "failed_step": idx + 1,
                    "results": results,
                }));
            }
            if idx + 1 < steps.len() {
                thread::sleep(Duration::from_millis(35));
            }
        }
        return Ok(json!({
            "ok": true,
            "completed_steps": results.len(),
            "results": results,
        }));
    }
    let res = execute_parsed_action(policy, action)?;
    *last_expected_cursor = current_cursor(policy);
    Ok(res)
}

fn execute_parsed_action(policy: &NodePolicy, action: &ParsedGuiAction) -> Result<Value, String> {
    match action {
        ParsedGuiAction::Click {
            x,
            y,
            button,
            count,
        } => desktop_input::desktop_input(
            policy,
            &json!({ "action": "click", "x": x, "y": y, "button": button, "count": count }),
        ),
        ParsedGuiAction::Move { x, y } => {
            desktop_input::desktop_input(policy, &json!({ "action": "move", "x": x, "y": y }))
        }
        ParsedGuiAction::Drag { x, y, to_x, to_y } => desktop_input::desktop_input(
            policy,
            &json!({ "action": "drag", "x": x, "y": y, "to_x": to_x, "to_y": to_y }),
        ),
        ParsedGuiAction::TypeText { text } => {
            desktop_input::desktop_input(policy, &json!({ "action": "type_text", "text": text }))
        }
        ParsedGuiAction::KeyPress { keys } => {
            desktop_input::desktop_input(policy, &json!({ "action": "key_press", "keys": keys }))
        }
        ParsedGuiAction::Scroll { x, y, delta_y } => {
            let mut payload = json!({ "action": "scroll", "delta_y": delta_y });
            if let (Some(cx), Some(cy)) = (x, y) {
                payload["x"] = json!(cx);
                payload["y"] = json!(cy);
            }
            desktop_input::desktop_input(policy, &payload)
        }
        ParsedGuiAction::Wait { ms } => {
            thread::sleep(Duration::from_millis((*ms).min(5000)));
            Ok(json!({ "ok": true, "waited_ms": ms }))
        }
        ParsedGuiAction::Sequence { steps } => {
            desktop_input::desktop_input(policy, &json!({ "action": "sequence", "steps": steps }))
        }
        ParsedGuiAction::Done { .. } | ParsedGuiAction::NeedsConfirmation { .. } => {
            Ok(json!({ "ok": true }))
        }
    }
}

/// Entry point for the dedicated `gui_live_navigate` MCP tool (Gemini Live Bidi / GPT Realtime).
pub fn tool_gui_live_navigate(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let cfg = load_config();
    let health = live_health_snapshot();
    let live_configured =
        cfg.is_active() && cfg.backend == GuiAgentBackend::Api && cfg.api.uses_live_stream();
    if !live_configured || health.fallback_active {
        return Err(
            "gui_live_navigate is unavailable (Live model is disabled or switched to standard fallback after connection errors). Use `gui_agent` instead."
                .to_string(),
        );
    }

    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("act")
        .to_ascii_lowercase();
    if !matches!(mode.as_str(), "act" | "locate" | "observe") {
        return Err(format!(
            "invalid mode '{mode}'; expected 'act', 'locate', or 'observe'"
        ));
    }

    let goal = args
        .get("goal")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (mode == "observe").then_some("Observe current screen state"))
        .ok_or("gui_live_navigate requires a non-empty 'goal' string")?;

    let max_steps = args
        .get("max_steps")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(1, MAX_STEPS_CAP))
        .unwrap_or(cfg.default_max_steps);
    let window_hint = args.get("window").and_then(Value::as_str);
    let confirm_destructive = args
        .get("confirm_destructive")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.confirm_destructive);

    if mode == "act" && confirm_destructive {
        if let Some(decision) = crate::gui_safety::classify_consequential_action(goal) {
            return Ok(json!({
                "ok": true,
                "mode": "act",
                "status": "needs_confirmation",
                "steps_taken": 0,
                "safety_category": decision.category.code(),
                "reason": decision.reason,
                "proposed_action": goal,
            }));
        }
    }

    let VisionEndpoint {
        url,
        model,
        api_key,
        ..
    } = resolve_vision_endpoint(&cfg)?;

    match run_live_stream_agent(
        policy,
        &cfg,
        &url,
        &model,
        api_key.as_deref().unwrap_or(""),
        &mode,
        goal,
        max_steps,
        confirm_destructive,
        window_hint,
    ) {
        Ok(val) => {
            record_live_runtime_success(&cfg.api.base_url, &cfg.api.model);
            Ok(val)
        }
        Err(err) => {
            if err.starts_with("ABORTED_BY_USER:") {
                return Err(err);
            }
            let (tripped, updated) =
                record_live_runtime_connection_error(&cfg.api.base_url, &cfg.api.model, &err);
            let code = updated
                .last_error_code
                .as_deref()
                .unwrap_or("LIVE_CONNECT_ERROR");
            if tripped {
                Err(format!(
                    "LIVE_MODEL_FALLBACK [{code}]: {err} (Live GUI Agent disabled after {} consecutive connection errors; switched automatically to standard `gui_agent` tool.)",
                    updated.consecutive_failures
                ))
            } else {
                Err(format!(
                    "LIVE_CONNECT_ERROR [{code}] ({}/{}): {err}",
                    updated.consecutive_failures, updated.failure_threshold
                ))
            }
        }
    }
}

/// Entry point for the `gui_agent` MCP tool.
pub fn tool_gui_agent(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let cfg = load_config();
    if !cfg.is_active() {
        return Err(
            "gui_agent is disabled or not configured. Enable it in the GUI Agent tab.".to_string(),
        );
    }

    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("act")
        .to_ascii_lowercase();
    if !matches!(
        mode.as_str(),
        "act" | "locate" | "observe" | "zoom" | "plan"
    ) {
        return Err(format!(
            "invalid mode '{mode}'; expected 'act', 'locate', 'observe', 'zoom', or 'plan'"
        ));
    }
    if mode == "plan" {
        return crate::plan_runner::execute_plan(policy, args);
    }
    if mode == "zoom" {
        return run_zoom_mode(args);
    }

    let confirm_destructive = args
        .get("confirm_destructive")
        .and_then(Value::as_bool)
        .unwrap_or(cfg.confirm_destructive);

    // Direct snapshot-scoped ref execution/lookup (@s<rev>:e<idx>) — strictly separated
    // from pixel coordinates, enforcing STALE_REF and observation-must-be-delivered.
    if let Some(ref_id) = args
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let resolved = match crate::uia_snapshot::resolve_ref(ref_id) {
            Ok(el) => el,
            Err(err) => {
                let status = match err {
                    crate::uia_snapshot::RefLookupError::StaleRef { .. } => "stale_ref",
                    _ => "error",
                };
                return Ok(json!({
                    "ok": false,
                    "mode": mode,
                    "status": status,
                    "error_code": err.code(),
                    "summary": err.message(),
                    "latest_snapshot_rev": crate::uia_snapshot::latest_snapshot_rev(),
                }));
            }
        };
        if mode == "locate" {
            return Ok(json!({
                "ok": true,
                "mode": "locate",
                "status": "completed",
                "backend_used": "fast_native",
                "grounding_source": "uia_snapshot_ref",
                "coordinates": {
                    "x": resolved.x,
                    "y": resolved.y,
                    "ref": resolved.ref_id,
                    "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
                },
                "matched_text": resolved.name,
                "control_type": resolved.control_type,
                "confidence": 1.0,
            }));
        }
        if confirm_destructive {
            let check_text = format!(
                "{} {}",
                args.get("goal").and_then(Value::as_str).unwrap_or(""),
                resolved.name
            );
            if let Some(decision) = crate::gui_safety::classify_consequential_action(&check_text) {
                return Ok(json!({
                    "ok": true,
                    "mode": "act",
                    "status": "needs_confirmation",
                    "backend_used": "fast_native",
                    "steps_taken": 0,
                    "safety_category": decision.category.code(),
                    "reason": decision.reason,
                    "proposed_action": format!("click {} ('{}') at ({}, {})", resolved.ref_id, resolved.name, resolved.x, resolved.y),
                    "coordinates": {
                        "x": resolved.x,
                        "y": resolved.y,
                        "ref": resolved.ref_id,
                        "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
                    },
                }));
            }
        }
        let window_hint_ref = args.get("window").and_then(Value::as_str);
        if let Some(text_to_set) = args.get("text").and_then(Value::as_str) {
            let pat_req = desktop_input::UiaPatternRequest {
                window: window_hint_ref,
                name: Some(resolved.name.as_str()),
                control_type: Some(resolved.control_type.as_str()),
                x: Some(resolved.x),
                y: Some(resolved.y),
                op: desktop_input::UiaPatternOp::SetValue(text_to_set.to_string()),
            };
            if let Ok(Some(pat)) = desktop_input::try_uia_pattern_action(&pat_req) {
                return Ok(json!({
                    "ok": true,
                    "mode": "act",
                    "status": "completed",
                    "backend_used": "fast_native",
                    "grounding_source": "uia_snapshot_ref",
                    "execution_layer": "uia_pattern",
                    "pattern_used": pat.pattern,
                    "elapsed_ms": pat.elapsed_ms,
                    "steps_taken": 1,
                    "coordinates": {
                        "x": resolved.x,
                        "y": resolved.y,
                        "ref": resolved.ref_id,
                        "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
                    },
                    "matched_text": resolved.name,
                    "summary": format!(
                        "Set value on snapshot ref {} ('{}') via {} ({}ms)",
                        resolved.ref_id, resolved.name, pat.pattern, pat.elapsed_ms
                    ),
                }));
            }
            let _ = desktop_input::desktop_input(
                policy,
                &json!({ "action": "click", "x": resolved.x, "y": resolved.y, "button": "left", "count": 1 }),
            )?;
            let type_res = desktop_input::desktop_input(
                policy,
                &json!({ "action": "type_text", "text": text_to_set }),
            )?;
            return Ok(json!({
                "ok": true,
                "mode": "act",
                "status": "completed",
                "backend_used": "fast_native",
                "grounding_source": "uia_snapshot_ref",
                "execution_layer": "foreground",
                "steps_taken": 1,
                "coordinates": {
                    "x": resolved.x,
                    "y": resolved.y,
                    "ref": resolved.ref_id,
                    "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
                },
                "matched_text": resolved.name,
                "type_result": type_res,
                "summary": format!("Focused snapshot ref {} ('{}') and typed text", resolved.ref_id, resolved.name),
            }));
        }

        let pat_req = desktop_input::UiaPatternRequest {
            window: window_hint_ref,
            name: Some(resolved.name.as_str()),
            control_type: Some(resolved.control_type.as_str()),
            x: Some(resolved.x),
            y: Some(resolved.y),
            op: desktop_input::UiaPatternOp::AutoClick,
        };
        if let Ok(Some(pat)) = desktop_input::try_uia_pattern_action(&pat_req) {
            return Ok(json!({
                "ok": true,
                "mode": "act",
                "status": "completed",
                "backend_used": "fast_native",
                "grounding_source": "uia_snapshot_ref",
                "execution_layer": "uia_pattern",
                "pattern_used": pat.pattern,
                "elapsed_ms": pat.elapsed_ms,
                "steps_taken": 1,
                "coordinates": {
                    "x": resolved.x,
                    "y": resolved.y,
                    "ref": resolved.ref_id,
                    "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
                },
                "matched_text": resolved.name,
                "summary": format!(
                    "Activated snapshot ref {} ('{}') via {} ({}ms)",
                    resolved.ref_id, resolved.name, pat.pattern, pat.elapsed_ms
                ),
            }));
        }

        let click_res = desktop_input::desktop_input(
            policy,
            &json!({ "action": "click", "x": resolved.x, "y": resolved.y, "button": "left", "count": 1 }),
        )?;
        return Ok(json!({
            "ok": true,
            "mode": "act",
            "status": "completed",
            "backend_used": "fast_native",
            "grounding_source": "uia_snapshot_ref",
            "execution_layer": "foreground",
            "steps_taken": 1,
            "coordinates": {
                "x": resolved.x,
                "y": resolved.y,
                "ref": resolved.ref_id,
                "monitor_id": crate::gui_safety::monitor_for_point(resolved.x, resolved.y),
            },
            "matched_text": resolved.name,
            "click_result": click_res,
            "summary": format!("Clicked snapshot ref {} ('{}') at ({}, {})", resolved.ref_id, resolved.name, resolved.x, resolved.y),
        }));
    }

    let goal = args
        .get("goal")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (mode == "observe").then_some("Observe current screen state"))
        .ok_or("gui_agent requires a non-empty 'goal' string (or 'ref')")?;

    let max_steps = args
        .get("max_steps")
        .and_then(Value::as_u64)
        .map(|v| (v as u32).clamp(1, MAX_STEPS_CAP))
        .unwrap_or(cfg.default_max_steps);
    let window_hint = args.get("window").and_then(Value::as_str);

    // Pre-execution safety ladder check for act mode before any fast-path click.
    if mode == "act" && confirm_destructive {
        if let Some(decision) = crate::gui_safety::classify_consequential_action(goal) {
            return Ok(json!({
                "ok": true,
                "mode": "act",
                "status": "needs_confirmation",
                "steps_taken": 0,
                "safety_category": decision.category.code(),
                "reason": decision.reason,
                "proposed_action": goal,
            }));
        }
    }

    // Tier-0 (UIA) + Tier-1 (Native OS OCR + semantic/fuzzy matcher) fast path for 'locate'
    // and straightforward single-click 'act' goals: resolves visible UI controls and text in
    // ~150-300ms without waking up or waiting on the VLM.
    let allow_fast_act = mode == "act"
        && crate::ocr_grounding::is_simple_click_goal(goal)
        && !(confirm_destructive && crate::ocr_grounding::is_destructive_goal(goal));
    if mode == "locate" || allow_fast_act {
        // Tier 0: UI Automation tree (cleaned query first, then unfiltered semantic scoring).
        let clean_query = crate::ocr_grounding::strip_leading_action_verb(goal);
        let (uia_elems, from_filtered_query): (Vec<Value>, bool) = {
            let found = desktop_input::desktop_input(
                policy,
                &json!({ "action": "get_tree", "window": window_hint, "query": clean_query, "max_items": 20 }),
            )
            .ok()
            .and_then(|t| t.get("elements").and_then(Value::as_array).cloned())
            .unwrap_or_default();
            if !found.is_empty() {
                (found, true)
            } else {
                let fallback = desktop_input::desktop_input(
                    policy,
                    &json!({ "action": "get_tree", "window": window_hint, "max_items": 60 }),
                )
                .ok()
                .and_then(|t| t.get("elements").and_then(Value::as_array).cloned())
                .unwrap_or_default();
                (fallback, false)
            }
        };
        {
            if !uia_elems.is_empty() {
                let elems = &uia_elems;
                let valid: Vec<&Value> = elems
                    .iter()
                    .filter(|e| {
                        e.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                            && e.get("x").and_then(Value::as_i64).is_some()
                            && e.get("y").and_then(Value::as_i64).is_some()
                            && e.get("width").and_then(Value::as_i64).is_none_or(|w| w > 0)
                            && e.get("height")
                                .and_then(Value::as_i64)
                                .is_none_or(|h| h > 0)
                    })
                    .collect();
                let picked = if from_filtered_query && valid.len() == 1 {
                    Some((valid[0], 1.0_f64))
                } else {
                    valid
                        .iter()
                        .filter_map(|e| {
                            let name = e.get("name").and_then(Value::as_str)?;
                            let x = e.get("x").and_then(Value::as_i64)?;
                            let y = e.get("y").and_then(Value::as_i64)?;
                            let s = crate::ocr_grounding::score_grounding_candidate(
                                goal, name, x, y, 0, 0,
                            );
                            (s >= 0.72).then_some((*e, s))
                        })
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                };
                if let Some((el, score)) = picked {
                    let x = el.get("x").and_then(Value::as_i64).unwrap_or(0);
                    let y = el.get("y").and_then(Value::as_i64).unwrap_or(0);
                    let name = el.get("name").and_then(Value::as_str).unwrap_or(goal);
                    if allow_fast_act {
                        let ctype_opt = el.get("control_type").and_then(Value::as_str);
                        let pat_req = desktop_input::UiaPatternRequest {
                            window: window_hint,
                            name: Some(name),
                            control_type: ctype_opt,
                            x: Some(x as i32),
                            y: Some(y as i32),
                            op: desktop_input::UiaPatternOp::AutoClick,
                        };
                        if let Ok(Some(pat)) = desktop_input::try_uia_pattern_action(&pat_req) {
                            return Ok(json!({
                                "ok": true,
                                "mode": "act",
                                "status": "completed",
                                "grounding_source": "uia_fast_path",
                                "execution_layer": "uia_pattern",
                                "pattern_used": pat.pattern,
                                "elapsed_ms": pat.elapsed_ms,
                                "steps_taken": 1,
                                "coordinates": { "x": x, "y": y },
                                "matched_text": name,
                                "confidence": (score * 100.0).round() / 100.0,
                                "summary": format!(
                                    "Activated UI Automation element '{name}' via {} ({}ms)",
                                    pat.pattern, pat.elapsed_ms
                                ),
                            }));
                        }
                        let click_res = desktop_input::desktop_input(
                            policy,
                            &json!({ "action": "click", "x": x, "y": y, "button": "left", "count": 1 }),
                        )?;
                        return Ok(json!({
                            "ok": true,
                            "mode": "act",
                            "status": "completed",
                            "grounding_source": "uia_fast_path",
                            "execution_layer": "foreground",
                            "steps_taken": 1,
                            "coordinates": { "x": x, "y": y },
                            "matched_text": name,
                            "confidence": (score * 100.0).round() / 100.0,
                            "click_result": click_res,
                            "summary": format!("Clicked UI Automation element '{name}' at ({x}, {y})"),
                        }));
                    }
                    return Ok(json!({
                        "ok": true,
                        "mode": "locate",
                        "status": "completed",
                        "grounding_source": "uia_fast_path",
                        "coordinates": { "x": x, "y": y },
                        "matched_text": name,
                        "confidence": (score * 100.0).round() / 100.0,
                        "thought": format!("Matched UI Automation element '{name}' (score {score:.2})"),
                    }));
                }
            }
        }

        // Capture ONE shared screenshot (DXGI fast path) for Tier 1 (OCR) and Tier 1.5 (Neural YOLO+CLIP).
        let shared_frame = crate::screen_stream::capture_fast_frame()
            .map(|f| f.image)
            .or_else(|_| crate::media::capture_primary_screen_image())
            .ok();

        // Tier 1: Native OS OCR + fuzzy/semantic/bilingual/spatial matcher (~150-350ms, 0 VLM RAM).
        if let Some(ref frame) = shared_frame {
            if let Ok(Some(m)) = crate::ocr_grounding::locate_via_ocr_in_image(goal, frame) {
                if allow_fast_act {
                    let click_res = desktop_input::desktop_input(
                        policy,
                        &json!({ "action": "click", "x": m.x, "y": m.y, "button": "left", "count": 1 }),
                    )?;
                    return Ok(json!({
                        "ok": true,
                        "mode": "act",
                        "status": "completed",
                        "grounding_source": "ocr_fast_path",
                        "steps_taken": 1,
                        "coordinates": { "x": m.x, "y": m.y },
                        "matched_text": m.text,
                        "confidence": (m.score * 100.0).round() / 100.0,
                        "ocr_ms": m.ocr_ms,
                        "screen": { "width": m.screen_w, "height": m.screen_h },
                        "click_result": click_res,
                        "summary": format!("Clicked OCR text '{}' at ({}, {}) in {}ms", m.text, m.x, m.y, m.ocr_ms),
                    }));
                }
                return Ok(json!({
                    "ok": true,
                    "mode": "locate",
                    "status": "completed",
                    "grounding_source": "ocr_fast_path",
                    "coordinates": { "x": m.x, "y": m.y },
                    "matched_text": m.text,
                    "confidence": (m.score * 100.0).round() / 100.0,
                    "ocr_ms": m.ocr_ms,
                    "screen": { "width": m.screen_w, "height": m.screen_h },
                    "thought": format!("Matched OCR text '{}' (score {:.2}) in {}ms", m.text, m.score, m.ocr_ms),
                }));
            }
            // Tier 1.5: Non-LLM neural grounding (OmniParser YOLOv8 icon_detect + CLIP ViT-B/32 ONNX)
            // handles textless icons, avatars, and visual controls without waking up llama-server.
            // Skipped in fast_native mode to strictly preserve the 0 MB neural/VLM RAM guarantee.
            if cfg.backend != GuiAgentBackend::FastNative {
                if let Ok(Some(nm)) = crate::neural_grounding::locate_in_image(goal, frame) {
                    if allow_fast_act {
                        let click_res = desktop_input::desktop_input(
                            policy,
                            &json!({ "action": "click", "x": nm.x, "y": nm.y, "button": "left", "count": 1 }),
                        )?;
                        return Ok(json!({
                            "ok": true,
                            "mode": "act",
                            "status": "completed",
                            "grounding_source": "neural_fast_path",
                            "steps_taken": 1,
                            "coordinates": { "x": nm.x, "y": nm.y },
                            "bbox": { "width": nm.width, "height": nm.height },
                            "confidence": (nm.score * 1000.0).round() / 1000.0,
                            "raw_sim": (nm.raw_sim * 1000.0).round() / 1000.0,
                            "margin": (nm.margin * 1000.0).round() / 1000.0,
                            "clip_prompt": nm.clip_prompt,
                            "yolo_ms": nm.yolo_ms,
                            "clip_ms": nm.clip_ms,
                            "boxes_detected": nm.boxes_detected,
                            "provider": nm.provider,
                            "screen": { "width": nm.screen_w, "height": nm.screen_h },
                            "click_result": click_res,
                            "summary": format!(
                                "Clicked neural-grounded icon at ({}, {}) (CLIP {:.3}, margin {:.3}, YOLO {}ms + CLIP {}ms, {} boxes)",
                                nm.x, nm.y, nm.raw_sim, nm.margin, nm.yolo_ms, nm.clip_ms, nm.boxes_detected
                            ),
                        }));
                    }
                    return Ok(json!({
                        "ok": true,
                        "mode": "locate",
                        "status": "completed",
                        "grounding_source": "neural_fast_path",
                        "coordinates": { "x": nm.x, "y": nm.y },
                        "bbox": { "width": nm.width, "height": nm.height },
                        "confidence": (nm.score * 1000.0).round() / 1000.0,
                        "raw_sim": (nm.raw_sim * 1000.0).round() / 1000.0,
                        "margin": (nm.margin * 1000.0).round() / 1000.0,
                        "clip_prompt": nm.clip_prompt,
                        "yolo_ms": nm.yolo_ms,
                        "clip_ms": nm.clip_ms,
                        "boxes_detected": nm.boxes_detected,
                        "screen": { "width": nm.screen_w, "height": nm.screen_h },
                        "provider": nm.provider,
                        "thought": format!(
                            "Matched visual UI element via OmniParser+CLIP [{}] (score {:.3}, YOLO {}ms + CLIP {}ms, {} boxes)",
                            nm.provider, nm.score, nm.yolo_ms, nm.clip_ms, nm.boxes_detected
                        ),
                    }));
                }
            }
        }
    }

    let mut guardrail_api_fallback_warning: Option<String> = None;
    let vision_endpoint = match resolve_vision_endpoint(&cfg) {
        Ok(ep) => ep,
        Err(err)
            if cfg.backend == GuiAgentBackend::FastNative
                || err.starts_with("FAST_NATIVE_NO_VLM:") =>
        {
            if mode == "observe" {
                let raw_tree = desktop_input::desktop_input(
                    policy,
                    &json!({ "action": "get_tree", "window": window_hint, "max_items": 160 }),
                );
                let raw_elems = raw_tree
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("elements").and_then(Value::as_array).cloned())
                    .unwrap_or_default();
                let snap = crate::uia_snapshot::create_snapshot(
                    &raw_elems,
                    window_hint.map(ToOwned::to_owned),
                    80,
                    None,
                    true,
                );
                let screenshot_path =
                    capture_ruled_frame_jpeg(75)
                        .ok()
                        .and_then(|(_, b64, _, _)| {
                            base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .ok()
                                .and_then(|bytes| {
                                    save_temp_gui_image("observe_ruler", &bytes, "jpg").ok()
                                })
                        });
                let monitors = crate::gui_safety::enumerate_monitors();
                return Ok(json!({
                    "ok": true,
                    "mode": "observe",
                    "status": "needs_vision_from_planner",
                    "backend_used": "fast_native",
                    "steps_taken": 0,
                    "snapshot_rev": snap.rev,
                    "is_sparse_tree": snap.is_sparse_tree,
                    "raw_count": snap.raw_count,
                    "pruned_count": snap.pruned_count,
                    "interactive_count": snap.interactive_count,
                    "elements": snap.elements,
                    "monitors": monitors,
                    "screenshot_path": screenshot_path,
                    "summary": format!(
                        "Captured skeleton UIA snapshot rev {} ({} elements, {} interactive, pruned from {}) + 1280x720 physical-ruler screenshot in fast_native (0 MB RAM) mode.",
                        snap.rev, snap.elements.len(), snap.interactive_count, snap.raw_count
                    ),
                    "reason": err,
                }));
            }
            let screenshot_path = capture_ruled_frame_jpeg(75)
                .ok()
                .and_then(|(_, b64, _, _)| {
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .ok()
                        .and_then(|bytes| save_temp_gui_image("escalate_ruler", &bytes, "jpg").ok())
                });
            return Ok(json!({
                "ok": true,
                "mode": mode,
                "status": "needs_vision_from_planner",
                "backend_used": "fast_native",
                "steps_taken": 0,
                "screenshot_path": screenshot_path,
                "monitors": crate::gui_safety::enumerate_monitors(),
                "summary": "Deterministic Tier-0 UIA and Tier-1 OCR did not resolve the target in fast_native (0 MB RAM) mode. Inspect screenshot_path (1280x720 with external physical coordinate ruler) in the outer planner or configure Cloud API / Gemini Live / Local GGUF.",
                "reason": err,
            }));
        }
        Err(err) if err.starts_with("INSUFFICIENT_MEMORY_OR_DISK:") => {
            if !cfg.api.base_url.trim().is_empty() && !cfg.api.model.trim().is_empty() {
                let mut api_fallback = cfg.clone();
                api_fallback.backend = GuiAgentBackend::Api;
                guardrail_api_fallback_warning = Some(err);
                resolve_vision_endpoint(&api_fallback)?
            } else {
                return Ok(json!({
                    "ok": true,
                    "mode": mode,
                    "status": "needs_vision_from_planner",
                    "backend_used": "fast_native",
                    "steps_taken": 0,
                    "guardrail_warning": err,
                    "summary": "Pre-flight memory/disk guardrail blocked local llama-server launch; fell back to fast_native. Use screen_capture from the outer planner or switch to Cloud API.",
                }));
            }
        }
        Err(err) => return Err(err),
    };
    let VisionEndpoint {
        url,
        model,
        api_key,
        extra_headers,
    } = vision_endpoint;

    let mut vlm_result: Value = (|| -> Result<Value, String> {
        // Scheme 2: True Live Video Stream path (Gemini Live Bidi or OpenAI GPT Realtime).
        let use_live = match cfg.api.transport_mode {
            ApiTransportMode::ScreenshotHttp => false,
            ApiTransportMode::LiveGemini | ApiTransportMode::LiveOpenAi => true,
            ApiTransportMode::Auto => crate::gui_live_ws::is_live_stream_model(&model),
        };
        if use_live {
            return run_live_stream_agent(
                policy,
                &cfg,
                &url,
                &model,
                api_key.as_deref().unwrap_or(""),
                &mode,
                goal,
                max_steps,
                confirm_destructive,
                window_hint,
            );
        }

        // Scheme 1: Classic Screenshot + Multi-Step Planned Batching (up to 16 moves per screenshot).
        let (cap_side, cap_quality) = if mode == "observe" {
            (1280, 75)
        } else {
            (1024, 65)
        };
        let (b64, width, height) = capture_frame_jpeg(policy, cap_side, cap_quality)?;

        if mode == "observe" {
            let content = call_vision_model(
                &url,
                &model,
                api_key.as_deref(),
                &extra_headers,
                "You are a concise desktop screen observer. Describe what is visible and directly answer the user's question.",
                goal,
                &b64,
                512,
            )?;
            return Ok(json!({
                "ok": true,
                "mode": "observe",
                "execution_scheme": "screenshot_planned_batch",
                "status": "completed",
                "summary": content,
                "screen": { "width": width, "height": height },
            }));
        }

        if mode == "locate" {
            let sys = "You are a GUI grounding model. Locate the requested UI element on the screenshot and respond ONLY with JSON: {\"action\":\"click\",\"x\":<int>,\"y\":<int>,\"coord_space\":\"normalized_1000\",\"thought\":\"<brief>\"}.";
            let raw = call_vision_model(
                &url,
                &model,
                api_key.as_deref(),
                &extra_headers,
                sys,
                goal,
                &b64,
                160,
            )?;
            let parsed = parse_model_step(&raw, width, height)?;
            let (x, y) = match parsed.action {
                ParsedGuiAction::Click { x, y, .. } | ParsedGuiAction::Move { x, y } => (x, y),
                other => return Err(format!("locate mode expected coordinates, got {:?}", other)),
            };
            return Ok(json!({
                "ok": true,
                "mode": "locate",
                "execution_scheme": "screenshot_planned_batch",
                "status": "completed",
                "grounding_source": "vlm",
                "coordinates": { "x": x, "y": y },
                "thought": parsed.thought,
                "screen": { "width": width, "height": height },
            }));
        }

        // Full 'act' loop with Phase 2 KillSwitchMonitor (<10ms Esc + corner + mouse drift)
        // and multi-step planning (up to MAX_PLANNED_BATCH_STEPS = 16 moves per screenshot).
        let kill_switch = crate::gui_safety::KillSwitchMonitor::start(cfg.kill_switch_enabled);
        let uia_hint = window_hint.and_then(|_| {
            desktop_input::desktop_input(
                policy,
                &json!({ "action": "get_tree", "window": window_hint, "max_items": 25 }),
            )
            .ok()
            .and_then(|v| serde_json::to_string(&v).ok())
            .map(|s| s.chars().take(800).collect::<String>())
        });

        let system_prompt = format!(
            "You are a fast desktop GUI automation agent. Screen size is {width}x{height}. \
             PLAN AHEAD: whenever multiple deterministic steps are visible on the current screenshot \
             (e.g. click search -> type text -> press enter, or clicking multiple buttons/fields), \
             return a SINGLE batched `sequence` of up to {MAX_PLANNED_BATCH_STEPS} moves in one response \
             to minimize screenshot round-trips! \
             Respond ONLY with a single flat JSON object. Examples: \
             {{\"thought\":\"...\",\"action\":\"sequence\",\"coord_space\":\"normalized_1000\",\"steps\":[{{\"action\":\"click\",\"x\":200,\"y\":120}},{{\"action\":\"type_text\",\"text\":\"hello\"}},{{\"action\":\"key_press\",\"keys\":[\"enter\"]}}]}} \
             or single step {{\"thought\":\"...\",\"action\":\"click\",\"x\":500,\"y\":300,\"coord_space\":\"normalized_1000\"}} \
             or {{\"thought\":\"...\",\"action\":\"done\",\"summary\":\"...\"}}. \
             Allowed actions: click(x,y,button?,count?), move(x,y), drag(x,y,to_x,to_y), \
             type_text(text), key_press(keys), scroll(x?,y?,delta_y), wait(ms), sequence(steps[1..={MAX_PLANNED_BATCH_STEPS}]), \
             done(summary), needs_confirmation(reason,proposed_action). \
             Use coord_space='normalized_1000' (0..1000) or exact pixels. \
             {}",
            if confirm_destructive {
                "Before permanently deleting files, sending messages, or making payments, return action='needs_confirmation'."
            } else {
                ""
            }
        );

        let mut history: Vec<String> = Vec::new();
        let mut last_expected_cursor: Option<(i32, i32)> = None;
        let mut current_frame = (b64, width, height);

        for step_idx in 1..=max_steps {
            if let Some(reason) = kill_switch.check(last_expected_cursor, current_cursor(policy)) {
                return Ok(json!({
                    "ok": true,
                    "mode": "act",
                    "execution_scheme": "screenshot_planned_batch",
                    "status": "aborted_by_user",
                    "steps_taken": step_idx - 1,
                    "summary": reason.message(),
                    "history": history,
                }));
            }

            let mut user_prompt = format!("Goal: {goal}\nTurn: {step_idx}/{max_steps}");
            if !history.is_empty() {
                user_prompt.push_str("\nPrevious turns:\n");
                for h in &history {
                    user_prompt.push_str("- ");
                    user_prompt.push_str(h);
                    user_prompt.push('\n');
                }
            }
            if step_idx == 1 {
                if let Some(ref tree) = uia_hint {
                    user_prompt.push_str("\nActive UI tree snippet:\n");
                    user_prompt.push_str(tree);
                }
            }

            let raw = call_vision_model(
                &url,
                &model,
                api_key.as_deref(),
                &extra_headers,
                &system_prompt,
                &user_prompt,
                &current_frame.0,
                768,
            )?;
            let parsed = parse_model_step(&raw, current_frame.1, current_frame.2)?;

            match &parsed.action {
                ParsedGuiAction::Done { summary } => {
                    return Ok(json!({
                        "ok": true,
                        "mode": "act",
                        "execution_scheme": "screenshot_planned_batch",
                        "status": "completed",
                        "steps_taken": step_idx,
                        "summary": summary,
                        "history": history,
                    }));
                }
                ParsedGuiAction::NeedsConfirmation {
                    reason,
                    proposed_action,
                } => {
                    return Ok(json!({
                        "ok": true,
                        "mode": "act",
                        "execution_scheme": "screenshot_planned_batch",
                        "status": "needs_confirmation",
                        "steps_taken": step_idx,
                        "reason": reason,
                        "proposed_action": proposed_action,
                        "history": history,
                    }));
                }
                _ => {
                    let exec_res = match execute_parsed_action_with_kill_switch(
                        policy,
                        &parsed.action,
                        &kill_switch,
                        &mut last_expected_cursor,
                    ) {
                        Ok(r) => r,
                        Err(e) if e.starts_with("ABORTED_BY_USER:") => {
                            return Ok(json!({
                                "ok": true,
                                "mode": "act",
                                "execution_scheme": "screenshot_planned_batch",
                                "status": "aborted_by_user",
                                "steps_taken": step_idx,
                                "summary": e,
                                "history": history,
                            }));
                        }
                        Err(e) => return Err(e),
                    };
                    history.push(format!(
                        "turn {step_idx}: {:?} -> ok={}",
                        parsed.action,
                        exec_res.get("ok").and_then(Value::as_bool).unwrap_or(true)
                    ));
                }
            }

            if step_idx < max_steps {
                let _ = wait_for_screen_settle(None, 180);
                current_frame = capture_frame_jpeg(policy, 1024, 65)?;
            }
        }

        Ok(json!({
            "ok": true,
            "mode": "act",
            "execution_scheme": "screenshot_planned_batch",
            "status": "max_steps_reached",
            "steps_taken": max_steps,
            "summary": "Reached max_steps before model reported completion.",
            "history": history,
        }))
    })()?;

    if let Some(warn) = guardrail_api_fallback_warning {
        if let Some(obj) = vlm_result.as_object_mut() {
            obj.insert("backend_used".to_string(), json!("api"));
            obj.insert("guardrail_warning".to_string(), json!(warn));
        }
    }
    Ok(vlm_result)
}

// ---------------------------------------------------------------------------
// llama-server Auto-Installer & Unified UI / HTTP Control API
// ---------------------------------------------------------------------------

/// Combined snapshot + curated catalog payload for Desktop & Web UIs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GuiAgentUiPayload {
    pub snapshot: GuiAgentSnapshot,
    pub catalog: Vec<GuiModelCatalogEntry>,
    pub hud_annotations_enabled: bool,
}

pub fn ui_payload() -> GuiAgentUiPayload {
    let snap = snapshot();
    let catalog = curated_model_catalog(&snap.hardware);
    GuiAgentUiPayload {
        snapshot: snap,
        catalog,
        hud_annotations_enabled: crate::gui_hud_overlay::is_hud_annotations_enabled(),
    }
}

/// Select the best prebuilt `llama.cpp` release zip asset name for this host.
fn select_llama_release_asset(assets: &[Value]) -> Option<(String, String)> {
    let patterns: &[&str] = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        &[
            "bin-win-vulkan-x64.zip",
            "bin-win-avx2-x64.zip",
            "bin-win-cpu-x64.zip",
        ]
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        &["bin-win-vulkan-arm64.zip", "bin-win-cpu-arm64.zip"]
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        &["bin-macos-arm64.tar.gz", "bin-macos-arm64.zip"]
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        &["bin-macos-x64.tar.gz", "bin-macos-x64.zip"]
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        &[
            "bin-ubuntu-vulkan-x64.tar.gz",
            "bin-ubuntu-x64.tar.gz",
            "bin-ubuntu-vulkan-x64.zip",
            "bin-ubuntu-x64.zip",
        ]
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        &["bin-ubuntu-vulkan-arm64.tar.gz", "bin-ubuntu-arm64.tar.gz"]
    } else {
        &[]
    };

    for suffix in patterns {
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.ends_with(suffix) && !url.is_empty() {
                return Some((name.to_string(), url.to_string()));
            }
        }
    }
    None
}

/// Auto-download prebuilt `llama-server` from `ggml-org/llama.cpp` GitHub Releases.
pub fn download_llama_server() -> Result<PathBuf, String> {
    if let Some(existing) = find_llama_server_binary() {
        return Ok(existing);
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(300))
        .user_agent("remote-harness-mcp-gui-agent")
        .build()
        .map_err(|e| format!("http client init failed: {e}"))?;

    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        rt.state = "downloading_runtime".to_string();
        rt.current_file = Some("llama.cpp release metadata".to_string());
        rt.bytes_downloaded = 0;
        rt.bytes_total = 0;
        rt.message = Some("Checking latest llama.cpp release...".to_string());
    }
    bump_revision();

    let rels: Vec<Value> = client
        .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=15")
        .send()
        .map_err(|e| format!("failed to query llama.cpp releases: {e}"))?
        .json()
        .map_err(|e| format!("invalid llama.cpp releases JSON: {e}"))?;

    let (asset_name, download_url) = rels
        .iter()
        .filter_map(|rel| rel.get("assets").and_then(Value::as_array))
        .find_map(|assets| select_llama_release_asset(assets))
        .ok_or(
            "no matching llama.cpp prebuilt archive found in recent releases for this OS/arch",
        )?;

    let dir = runtime_storage_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create runtime dir {}: {e}", dir.display()))?;
    let zip_path = dir.join(&asset_name);

    let mut resp = client
        .get(&download_url)
        .send()
        .map_err(|e| format!("failed to download {asset_name}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "GitHub returned HTTP {} for {asset_name}",
            resp.status()
        ));
    }
    let total = resp.content_length().unwrap_or(0);
    {
        let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        rt.current_file = Some(asset_name.clone());
        rt.bytes_downloaded = 0;
        rt.bytes_total = total;
        rt.message = Some(format!("Downloading {asset_name}"));
    }
    bump_revision();

    let mut out = fs::File::create(&zip_path)
        .map_err(|e| format!("failed to create {}: {e}", zip_path.display()))?;
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    loop {
        let n = resp
            .read(&mut buf)
            .map_err(|e| format!("read error downloading {asset_name}: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("write error saving {asset_name}: {e}"))?;
        downloaded += n as u64;
        if let Ok(mut rt) = runtime_lock().try_lock() {
            rt.bytes_downloaded = downloaded;
        }
    }
    drop(out);

    let zip_file = fs::File::open(&zip_path)
        .map_err(|e| format!("failed to reopen {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(zip_file)
        .map_err(|e| format!("invalid zip archive {asset_name}: {e}"))?;
    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("zip entry error: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Ok(entry_name) = entry.name() else {
            continue;
        };
        let Some(fname) = Path::new(entry_name.as_ref())
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let keep = fname == "llama-server"
            || fname == "llama-server.exe"
            || fname.ends_with(".dll")
            || fname.ends_with(".dylib")
            || fname.contains(".so");
        if !keep {
            continue;
        }
        let dest = dir.join(&fname);
        let mut f = fs::File::create(&dest)
            .map_err(|e| format!("failed to extract {}: {e}", dest.display()))?;
        std::io::copy(&mut entry, &mut f)
            .map_err(|e| format!("failed writing {}: {e}", dest.display()))?;
        #[cfg(unix)]
        if fname == "llama-server" {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
        }
    }
    let _ = fs::remove_file(&zip_path);

    find_llama_server_binary()
        .ok_or_else(|| format!("extracted {asset_name}, but llama-server executable was not found"))
}

/// Spawn a background download + setup + activation task for a local HF model.
pub fn start_download_and_activate_local(
    catalog_id: Option<String>,
    repo_id: String,
    gguf_file: String,
    mmproj_file: Option<String>,
) -> Result<(), String> {
    if repo_id.trim().is_empty() || gguf_file.trim().is_empty() {
        return Err("repo_id and gguf_file are required".to_string());
    }
    {
        let rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
        if matches!(
            rt.state.as_str(),
            "downloading_runtime" | "downloading_model" | "starting"
        ) {
            return Err(format!("GUI Agent runtime is already busy ({})", rt.state));
        }
    }

    let _ = thread::Builder::new()
        .name("rhm-gui-download".to_string())
        .spawn(move || {
            let result: Result<(), String> = (|| {
                let _ = download_llama_server()?;
                let dest_dir = models_storage_dir().join(sanitize_path_segment(&repo_id));
                let _ = download_hf_file(&repo_id, &gguf_file, &dest_dir)?;
                if let Some(ref mm) = mmproj_file {
                    if !mm.trim().is_empty() {
                        let _ = download_hf_file(&repo_id, mm, &dest_dir)?;
                    }
                }
                let mut cfg = load_config();
                cfg.backend = GuiAgentBackend::LocalHf;
                cfg.enabled = true;
                cfg.local.catalog_id = catalog_id;
                cfg.local.repo_id = repo_id;
                cfg.local.gguf_file = gguf_file;
                cfg.local.mmproj_file = mmproj_file;
                save_config(&cfg)?;
                Ok(())
            })();

            let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
            match result {
                Ok(()) => {
                    rt.state = "idle".to_string();
                    rt.current_file = None;
                    rt.message =
                        Some("Model downloaded & GUI Agent activated (on-demand)".to_string());
                }
                Err(err) => {
                    rt.state = "error".to_string();
                    rt.message = Some(err);
                }
            }
            drop(rt);
            bump_revision();
        });

    Ok(())
}

/// Test reachability of an OpenAI-compatible, Gemini Live, or OpenAI Realtime API endpoint.
pub fn test_api_endpoint(base_url: &str, api_key: Option<&str>) -> Result<Value, String> {
    test_api_endpoint_with_mode(base_url, api_key, None, ApiTransportMode::Auto)
}

pub fn test_api_endpoint_with_mode(
    base_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
    transport_mode: ApiTransportMode,
) -> Result<Value, String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("base_url must not be empty".to_string());
    }
    let tmp_cfg = ApiBackendConfig {
        base_url: base.to_string(),
        api_key: api_key.map(|s| s.trim().to_string()),
        model: model.unwrap_or("").trim().to_string(),
        transport_mode,
        ..Default::default()
    };
    let protocol = tmp_cfg.effective_protocol();
    let key_trimmed = api_key.map(str::trim).filter(|k| !k.is_empty());

    // Validate WS URL formation for Live protocols up front.
    if protocol == "gemini_bidi" {
        let _ = crate::gui_live_ws::build_live_ws_url(base, key_trimmed.unwrap_or("test-key"))?;
    } else if protocol == "openai_realtime" {
        let m = if tmp_cfg.model.is_empty() {
            "gpt-realtime"
        } else {
            tmp_cfg.model.as_str()
        };
        let _ = crate::gui_live_ws::build_openai_realtime_ws_url(base, m)?;
    }

    let is_google_direct = base
        .to_ascii_lowercase()
        .contains("generativelanguage.googleapis.com");
    let models_url = if is_google_direct {
        let clean = base
            .trim_end_matches("/v1beta")
            .trim_end_matches("/v1")
            .trim_end_matches('/');
        if let Some(k) = key_trimmed {
            format!("{clean}/v1beta/models?key={k}")
        } else {
            format!("{clean}/v1beta/models")
        }
    } else if base.ends_with("/chat/completions") {
        base.trim_end_matches("/chat/completions").to_string() + "/models"
    } else {
        format!("{base}/models")
    };

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let mut req = client.get(&models_url);
    if !is_google_direct {
        if let Some(key) = key_trimmed {
            req = req.bearer_auth(key);
        }
    }
    let started = Instant::now();
    let resp = req
        .send()
        .map_err(|e| format!("API test failed ({base}): {e}"))?;
    let status = resp.status();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if !status.is_success() {
        return Err(format!(
            "API endpoint returned HTTP {status} ({elapsed_ms}ms, protocol={protocol})"
        ));
    }
    Ok(json!({
        "ok": true,
        "protocol": protocol,
        "status": status.as_u16(),
        "elapsed_ms": elapsed_ms,
    }))
}

/// Unified control action dispatcher for Desktop IPC and Web/Local HTTP control.
pub fn handle_control_action(args: &Value) -> Result<Value, String> {
    let op = args.get("op").and_then(Value::as_str).unwrap_or("status");

    match op {
        "status" => serde_json::to_value(ui_payload())
            .map_err(|e| format!("failed to serialize gui_agent state: {e}")),
        "set_enabled" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("missing boolean 'enabled'")?;
            let mut cfg = load_config();
            cfg.enabled = enabled;
            save_config(&cfg)?;
            if !enabled {
                reset_live_health();
            } else if cfg.backend == GuiAgentBackend::Api && cfg.api.uses_live_stream() {
                let _ = verify_live_model_availability(&cfg);
            }
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "set_backend" => {
            let raw = args
                .get("backend")
                .and_then(Value::as_str)
                .ok_or("missing string 'backend'")?;
            let backend = match raw {
                "fast_native" => GuiAgentBackend::FastNative,
                "local_hf" => GuiAgentBackend::LocalHf,
                "api" => GuiAgentBackend::Api,
                other => return Err(format!("unknown backend '{other}'")),
            };
            let mut cfg = load_config();
            if cfg.backend == GuiAgentBackend::LocalHf && backend != GuiAgentBackend::LocalHf {
                let _ = stop_local_runtime();
            }
            cfg.backend = backend;
            if let Some(activate) = args.get("activate").and_then(Value::as_bool) {
                cfg.enabled = activate;
            }
            save_config(&cfg)?;
            if cfg.is_active() && cfg.backend == GuiAgentBackend::Api && cfg.api.uses_live_stream()
            {
                let _ = verify_live_model_availability(&cfg);
            } else {
                reset_live_health();
            }
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "download_and_activate_local" => {
            let hw = detect_hardware_profile();
            let catalog = curated_model_catalog(&hw);
            let (catalog_id, repo_id, gguf_file, mmproj_file, required_disk_gb, already_downloaded) =
                if let Some(cid) = args
                    .get("catalog_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let entry = catalog
                        .into_iter()
                        .find(|m| m.id == cid)
                        .ok_or_else(|| format!("unknown catalog_id '{cid}'"))?;
                    (
                        Some(entry.id),
                        entry.repo_id,
                        entry.gguf_file,
                        entry.mmproj_file,
                        entry.disk_gb,
                        entry.downloaded,
                    )
                } else {
                    let repo = args
                        .get("repo_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let gguf = args
                        .get("gguf_file")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let mm = args
                        .get("mmproj_file")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    (None, repo, gguf, mm, 4.0, false)
                };
            if !already_downloaded {
                evaluate_download_guardrail(hw.free_disk_gb, required_disk_gb, &hw.storage_root)?;
            }
            start_download_and_activate_local(catalog_id, repo_id, gguf_file, mmproj_file)?;
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "configure_api" => {
            let base_url = args
                .get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if base_url.is_empty() || model.is_empty() {
                return Err("base_url and model are required".to_string());
            }
            let mut cfg = load_config();
            if cfg.backend == GuiAgentBackend::LocalHf {
                let _ = stop_local_runtime();
            }
            cfg.backend = GuiAgentBackend::Api;
            cfg.api.base_url = base_url;
            cfg.api.model = model;
            if let Some(raw_mode) = args.get("transport_mode").and_then(Value::as_str) {
                cfg.api.transport_mode = ApiTransportMode::parse(raw_mode)?;
            }
            if let Some(key) = args.get("api_key").and_then(Value::as_str) {
                if !key.trim().is_empty() {
                    cfg.api.api_key = Some(key.trim().to_string());
                }
            }
            if let Some(oid) = args.get("orchestrator_endpoint_id").and_then(Value::as_str) {
                cfg.api.orchestrator_endpoint_id = if oid.trim().is_empty() {
                    None
                } else {
                    Some(oid.trim().to_string())
                };
            }
            if args
                .get("activate")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                cfg.enabled = true;
            }
            save_config(&cfg)?;
            if cfg.is_active() && cfg.api.uses_live_stream() {
                let _ = verify_live_model_availability(&cfg);
            } else {
                reset_live_health();
            }
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "test_api" => {
            let cfg = load_config();
            let base = args
                .get("base_url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&cfg.api.base_url);
            let key = args
                .get("api_key")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or(cfg.api.api_key.as_deref());
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or(if cfg.api.model.is_empty() {
                    None
                } else {
                    Some(cfg.api.model.as_str())
                });
            let transport_mode = match args.get("transport_mode").and_then(Value::as_str) {
                Some(raw) => ApiTransportMode::parse(raw)?,
                None => cfg.api.transport_mode,
            };
            let res = test_api_endpoint_with_mode(base, key, model, transport_mode);
            let matches_saved_live = cfg.backend == GuiAgentBackend::Api
                && cfg.api.uses_live_stream()
                && base.trim().trim_end_matches('/')
                    == cfg.api.base_url.trim().trim_end_matches('/')
                && model.unwrap_or("").trim() == cfg.api.model.trim();
            if matches_saved_live {
                match &res {
                    Ok(_) => mark_live_verified(&cfg.api.base_url, &cfg.api.model),
                    Err(err) => {
                        let _ = record_live_probe_failure(&cfg.api.base_url, &cfg.api.model, err);
                    }
                }
            }
            res
        }
        "stop_runtime" => {
            stop_local_runtime()?;
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "delete_local_model" => {
            let catalog_id = args
                .get("catalog_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (repo_id, gguf_file, mmproj_file) = if let Some(cid) = catalog_id {
                let hw = detect_hardware_profile();
                let entry = curated_model_catalog(&hw)
                    .into_iter()
                    .find(|m| m.id == cid)
                    .ok_or_else(|| format!("unknown catalog model '{cid}'"))?;
                (entry.repo_id, entry.gguf_file, entry.mmproj_file)
            } else {
                let repo = args
                    .get("repo_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let gguf = args
                    .get("gguf_file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mm = args
                    .get("mmproj_file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if repo.is_empty() || gguf.is_empty() {
                    return Err("catalog_id or repo_id+gguf_file is required".to_string());
                }
                (repo, gguf, mm)
            };

            let mut cfg = load_config();
            let was_active_model = cfg.backend == GuiAgentBackend::LocalHf
                && cfg.local.repo_id == repo_id
                && cfg.local.gguf_file == gguf_file;
            if was_active_model {
                let _ = stop_local_runtime();
                cfg.enabled = false;
                save_config(&cfg)?;
            }

            let model_dir = models_storage_dir().join(sanitize_path_segment(&repo_id));
            let mut removed_bytes: u64 = 0;
            for candidate in [
                Some(model_dir.join(&gguf_file)),
                Some(model_dir.join(format!("{gguf_file}.part"))),
                mmproj_file.as_ref().map(|m| model_dir.join(m)),
                mmproj_file
                    .as_ref()
                    .map(|m| model_dir.join(format!("{m}.part"))),
            ]
            .into_iter()
            .flatten()
            {
                if let Ok(meta) = fs::metadata(&candidate) {
                    if meta.is_file() {
                        removed_bytes = removed_bytes.saturating_add(meta.len());
                        let _ = fs::remove_file(&candidate);
                    }
                }
            }
            if let Ok(mut rd) = fs::read_dir(&model_dir) {
                if rd.next().is_none() {
                    let _ = fs::remove_dir(&model_dir);
                }
            }
            if was_active_model {
                {
                    let mut rt = runtime_lock().lock().unwrap_or_else(|p| p.into_inner());
                    rt.state = "idle".to_string();
                    rt.current_file = None;
                    rt.bytes_downloaded = 0;
                    rt.bytes_total = 0;
                    rt.message = Some(format!(
                        "Deleted local model ({:.1} MB freed)",
                        removed_bytes as f64 / (1024.0 * 1024.0)
                    ));
                    bump_revision();
                }
            } else {
                bump_revision();
            }
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "update_settings" => {
            let mut cfg = load_config();
            if let Some(v) = args.get("default_max_steps").and_then(Value::as_u64) {
                cfg.default_max_steps = (v as u32).clamp(1, MAX_STEPS_CAP);
            }
            if let Some(v) = args.get("confirm_destructive").and_then(Value::as_bool) {
                cfg.confirm_destructive = v;
            }
            if let Some(v) = args.get("kill_switch_enabled").and_then(Value::as_bool) {
                cfg.kill_switch_enabled = v;
            }
            if let Some(v) = args.get("idle_unload_sec").and_then(Value::as_u64) {
                cfg.local.idle_unload_sec = v;
            }
            let mut runtime_settings_changed = false;
            if let Some(v) = args.get("gpu_layers").and_then(Value::as_i64) {
                let next = v.clamp(0, 999) as i32;
                if cfg.local.gpu_layers != next {
                    cfg.local.gpu_layers = next;
                    runtime_settings_changed = true;
                }
            }
            if let Some(v) = args.get("context_size").and_then(Value::as_u64) {
                let next = (v as u32).clamp(1024, MAX_CONTEXT_SIZE);
                if cfg.local.context_size != next {
                    cfg.local.context_size = next;
                    runtime_settings_changed = true;
                }
            }
            if let Some(v) = args.get("no_mmproj_offload").and_then(Value::as_bool) {
                if cfg.local.no_mmproj_offload != v {
                    cfg.local.no_mmproj_offload = v;
                    runtime_settings_changed = true;
                }
            }
            if let Some(storage_val) = args.get("storage_dir") {
                let next_dir = storage_val
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                if cfg.local.storage_dir != next_dir {
                    cfg.local.storage_dir = next_dir;
                    runtime_settings_changed = true;
                }
            }
            if runtime_settings_changed {
                let _ = stop_local_runtime();
            }
            save_config(&cfg)?;
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "set_hud_annotations" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("missing boolean 'enabled'")?;
            let mut cfg = load_config();
            cfg.hud_annotations_enabled = enabled;
            save_config(&cfg)?;
            crate::gui_hud_overlay::set_hud_annotations_enabled(enabled);
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        "clear_hud_annotations" => {
            crate::gui_hud_overlay::clear_annotations()?;
            serde_json::to_value(ui_payload())
                .map_err(|e| format!("failed to serialize gui_agent state: {e}"))
        }
        other => Err(format!("unknown gui_agent op '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn hardware_fit_estimates_tiers_correctly() {
        assert_eq!(estimate_fit(16.0, 6.8), HardwareFit::Recommended);
        assert_eq!(estimate_fit(10.0, 6.8), HardwareFit::Tight);
        assert_eq!(estimate_fit(8.0, 6.8), HardwareFit::InsufficientRam);
    }

    #[test]
    fn parses_json_normalized_and_pixel_actions() {
        let raw = r#"```json
        {"thought":"click save","action":"click","x":500,"y":250,"coord_space":"normalized_1000"}
        ```"#;
        let step = parse_model_step(raw, 2000, 1000).expect("parse normalized click");
        assert_eq!(step.thought.as_deref(), Some("click save"));
        assert_eq!(
            step.action,
            ParsedGuiAction::Click {
                x: 1000,
                y: 250,
                button: "left".to_string(),
                count: 1,
            }
        );
    }

    #[test]
    fn parses_ui_tars_dialect_actions() {
        let raw = "Thought: open settings\nAction: left_double(start_box='(500,500)')";
        let step = parse_model_step(raw, 1920, 1080).expect("parse ui-tars double click");
        assert_eq!(step.thought.as_deref(), Some("open settings"));
        assert_eq!(
            step.action,
            ParsedGuiAction::Click {
                x: 960,
                y: 540,
                button: "left".to_string(),
                count: 2,
            }
        );

        let done = parse_model_step("Action: finished(content='All set')", 1920, 1080)
            .expect("parse finished");
        assert_eq!(
            done.action,
            ParsedGuiAction::Done {
                summary: "All set".to_string()
            }
        );
    }

    fn test_temp_dir(prefix: &str) -> PathBuf {
        let name = format!("{prefix}-{}", uuid::Uuid::new_v4());
        let candidates = [
            std::env::temp_dir().join(&name),
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/tmp")
                .join(&name),
        ];
        for dir in candidates {
            if fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
        panic!("failed to create test temp dir for {prefix}");
    }

    #[test]
    fn config_roundtrip_and_sanitization_hide_api_key() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_temp_dir("rhm-gui-test");
        let prev = std::env::var_os("MESH_CONFIG_DIR");
        std::env::set_var("MESH_CONFIG_DIR", &dir);

        let mut cfg = GuiAgentConfig {
            enabled: true,
            backend: GuiAgentBackend::Api,
            ..Default::default()
        };
        cfg.api.base_url = "https://api.example.com/v1/".to_string();
        cfg.api.api_key = Some("sk-secret-1234567890".to_string());
        cfg.api.model = "vision-fast".to_string();
        save_config(&cfg).expect("save config");

        let loaded = load_config();
        assert!(loaded.is_active());
        assert_eq!(loaded.api.base_url, "https://api.example.com/v1");

        let snap = snapshot();
        assert!(snap.active);
        assert!(snap.api.has_api_key);
        assert_eq!(snap.api.api_key_hint.as_deref(), Some("sk-...7890"));

        if let Some(p) = prev {
            std::env::set_var("MESH_CONFIG_DIR", p);
        } else {
            std::env::remove_var("MESH_CONFIG_DIR");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_initialize_instructions_for_reflects_live_and_standard_modes() {
        let mut cfg = GuiAgentConfig::default();
        let mut health = LiveHealthSnapshot::default();
        assert!(build_initialize_instructions_for(&cfg, &health).is_none());

        cfg.enabled = true;
        cfg.backend = GuiAgentBackend::FastNative;
        let fast_instr = build_initialize_instructions_for(&cfg, &health)
            .expect("fast_native instructions when enabled");
        assert!(fast_instr.contains("standard screenshot/plan mode"));
        assert!(!fast_instr.contains("gui_live_navigate"));

        cfg.backend = GuiAgentBackend::Api;
        cfg.api.base_url = "http://127.0.0.1:2048/v1".to_string();
        cfg.api.model = "gemini-3.1-flash-live-preview".to_string();
        cfg.api.transport_mode = ApiTransportMode::LiveGemini;

        // Unverified Live API must fall back to standard instructions.
        let unverified_instr = build_initialize_instructions_for(&cfg, &health)
            .expect("fallback instructions when unverified");
        assert!(unverified_instr.contains("standard screenshot/plan mode"));
        assert!(!unverified_instr.contains("gui_live_navigate"));

        // Verified Live API switches instructions to gui_live_navigate.
        health.verified = true;
        health.fallback_active = false;
        health.checked_base_url = Some("http://127.0.0.1:2048/v1".to_string());
        health.checked_model = Some("gemini-3.1-flash-live-preview".to_string());
        let live_instr = build_initialize_instructions_for(&cfg, &health)
            .expect("live API instructions when verified");
        assert!(live_instr.contains("Gemini Live (Bidi WS)"));
        assert!(live_instr.contains("gui_live_navigate"));

        // Tripped fallback switches back to standard instructions.
        health.fallback_active = true;
        let fallback_instr = build_initialize_instructions_for(&cfg, &health)
            .expect("fallback instructions when tripped");
        assert!(fallback_instr.contains("standard screenshot/plan mode"));
        assert!(!fallback_instr.contains("gui_live_navigate"));

        cfg.api.transport_mode = ApiTransportMode::ScreenshotHttp;
        let http_instr = build_initialize_instructions_for(&cfg, &health)
            .expect("screenshot_http instructions when enabled");
        assert!(http_instr.contains("screenshot_http"));
        assert!(!http_instr.contains("gui_live_navigate"));
    }

    #[test]
    fn classify_live_error_code_and_circuit_breaker_threshold() {
        assert_eq!(
            classify_live_error_code("API endpoint returned HTTP 503 Service Unavailable (12ms)"),
            "HTTP_503"
        );
        assert_eq!(
            classify_live_error_code("Direct TLS WebSocket (wss:// / https://) is not supported"),
            "WS_TLS_UNSUPPORTED"
        );
        assert_eq!(
            classify_live_error_code(
                "Live WS connect to 127.0.0.1:2048 failed: connection refused"
            ),
            "CONNECTION_REFUSED"
        );

        reset_live_health();
        mark_live_verified("http://127.0.0.1:2048/v1", "gemini-3.1-flash-live-preview");
        let (t1, h1) = record_live_runtime_connection_error(
            "http://127.0.0.1:2048/v1",
            "gemini-3.1-flash-live-preview",
            "Live WS connect failed: connection refused",
        );
        assert!(!t1);
        assert!(!h1.fallback_active);
        assert_eq!(h1.consecutive_failures, 1);

        let (t2, h2) = record_live_runtime_connection_error(
            "http://127.0.0.1:2048/v1",
            "gemini-3.1-flash-live-preview",
            "Live WS connect failed: connection refused",
        );
        assert!(!t2);
        assert!(!h2.fallback_active);
        assert_eq!(h2.consecutive_failures, 2);

        let (t3, h3) = record_live_runtime_connection_error(
            "http://127.0.0.1:2048/v1",
            "gemini-3.1-flash-live-preview",
            "Live WS connect failed: connection refused",
        );
        assert!(t3);
        assert!(h3.fallback_active);
        assert!(!h3.verified);
        assert_eq!(h3.consecutive_failures, 3);
        assert_eq!(h3.last_error_code.as_deref(), Some("CONNECTION_REFUSED"));
        reset_live_health();
    }

    #[test]
    fn parse_malformed_qwen_unquoted_key() {
        let raw = r#"{"action":"left_click","x":392,y:105,"coord_space":"normalized_1000","thought":"Click Search Orders"}"#;
        let step = parse_model_step(raw, 1920, 1280).expect("should quote bare key and parse");
        match step.action {
            ParsedGuiAction::Click { x, y, .. } => {
                assert_eq!(x, scale_coord(392, 1920, true));
                assert_eq!(y, scale_coord(105, 1280, true));
            }
            other => panic!("expected Click, got {other:?}"),
        }
    }

    #[test]
    fn parse_malformed_qwen_comma_coord() {
        let raw = r#"{"action":"click","x":392,109,"y":109,"coord_space":"normalized_1000","thought":"Clicking Search Orders"}"#;
        let step = parse_model_step(raw, 1920, 1280).expect("should sanitize and parse");
        match step.action {
            ParsedGuiAction::Click { x, y, .. } => {
                assert_eq!(x, scale_coord(392, 1920, true));
                assert_eq!(y, scale_coord(109, 1280, true));
            }
            other => panic!("expected Click, got {other:?}"),
        }
    }

    #[test]
    fn parse_planned_sequence_scales_normalized_coords_and_caps_at_16() {
        let mut raw_steps = Vec::new();
        for i in 0..20 {
            raw_steps.push(json!({
                "action": "click",
                "x": 500,
                "y": 250 + i
            }));
        }
        let payload = json!({
            "action": "sequence",
            "coord_space": "normalized_1000",
            "steps": raw_steps
        });
        let step = parse_json_step(&payload, 2000, 1000).expect("parse 16-step sequence");
        match step.action {
            ParsedGuiAction::Sequence { steps } => {
                assert_eq!(steps.len(), MAX_PLANNED_BATCH_STEPS);
                assert_eq!(steps[0]["action"], "click");
                assert_eq!(steps[0]["x"], scale_coord(500, 2000, true));
                assert_eq!(steps[0]["y"], scale_coord(250, 1000, true));
            }
            other => panic!("expected Sequence, got {other:?}"),
        }
    }

    #[test]
    fn curated_catalog_lists_models_with_fit_badges() {
        let hw = HardwareProfile {
            total_ram_gb: 16.0,
            available_ram_gb: 10.0,
            available_commit_gb: 12.0,
            total_commit_gb: 24.0,
            free_disk_gb: 50.0,
            system_drive_free_gb: 20.0,
            storage_root: "D:\\rhm-models".to_string(),
            storage_source: "config".to_string(),
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            recommended_compute: "vulkan".to_string(),
        };
        let catalog = curated_model_catalog(&hw);
        assert!(catalog.len() >= 5);
        assert!(catalog.iter().any(|m| m.id == "qwen3-vl-4b-q4km"));
        assert!(catalog.iter().any(|m| m.id == "holo2-4b-q4km"));
        assert!(catalog
            .iter()
            .all(|m| m.disk_gb > 0.0 && m.peak_ram_gb > 0.0));
    }

    #[test]
    fn fast_native_default_is_configured_and_zero_ram() {
        let cfg = GuiAgentConfig::default();
        assert_eq!(cfg.backend, GuiAgentBackend::FastNative);
        assert!(cfg.is_configured());
        assert_eq!(cfg.local.idle_unload_sec, DEFAULT_IDLE_UNLOAD_SEC);
        assert_eq!(cfg.local.context_size, DEFAULT_CONTEXT_SIZE);
        assert!(!cfg.local.no_mmproj_offload);
    }

    #[test]
    fn effective_storage_root_respects_env_and_config_precedence() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let cfg_dir = test_temp_dir("rhm-gui-storage-cfg");
        let custom_dir = test_temp_dir("rhm-gui-storage-custom");
        let env_dir = test_temp_dir("rhm-gui-storage-env");

        let prev_cfg = std::env::var_os("MESH_CONFIG_DIR");
        let prev_storage = std::env::var_os("RHM_GUI_STORAGE_DIR");
        std::env::set_var("MESH_CONFIG_DIR", &cfg_dir);
        std::env::remove_var("RHM_GUI_STORAGE_DIR");

        let (root_default, src_default) = effective_storage_root();
        assert_eq!(root_default, cfg_dir);
        assert_eq!(src_default, "default");

        let mut cfg = GuiAgentConfig::default();
        cfg.local.storage_dir = Some(custom_dir.to_string_lossy().into_owned());
        save_config(&cfg).expect("save custom storage_dir");
        let (root_cfg, src_cfg) = effective_storage_root();
        assert_eq!(root_cfg, custom_dir);
        assert_eq!(src_cfg, "config");

        std::env::set_var("RHM_GUI_STORAGE_DIR", &env_dir);
        let (root_env, src_env) = effective_storage_root();
        assert_eq!(root_env, env_dir);
        assert_eq!(src_env, "env");

        match prev_cfg {
            Some(v) => std::env::set_var("MESH_CONFIG_DIR", v),
            None => std::env::remove_var("MESH_CONFIG_DIR"),
        }
        match prev_storage {
            Some(v) => std::env::set_var("RHM_GUI_STORAGE_DIR", v),
            None => std::env::remove_var("RHM_GUI_STORAGE_DIR"),
        }
        let _ = fs::remove_dir_all(&cfg_dir);
        let _ = fs::remove_dir_all(&custom_dir);
        let _ = fs::remove_dir_all(&env_dir);
    }

    #[test]
    fn preflight_guardrails_block_low_commit_or_low_disk() {
        assert!(evaluate_download_guardrail(10.0, 3.8, "D:\\rhm-models").is_ok());
        let dl_err = evaluate_download_guardrail(4.0, 3.8, "C:\\Users\\test").unwrap_err();
        assert!(dl_err.starts_with("INSUFFICIENT_DISK_SPACE:"));

        assert!(evaluate_spawn_guardrail(8.0, 6.0, 5.5).is_ok());
        let ram_err = evaluate_spawn_guardrail(5.0, 6.0, 5.5).unwrap_err();
        assert!(ram_err.starts_with("INSUFFICIENT_MEMORY_OR_DISK:"));
        let disk_err = evaluate_spawn_guardrail(12.0, 1.2, 5.5).unwrap_err();
        assert!(disk_err.starts_with("INSUFFICIENT_MEMORY_OR_DISK:"));
    }

    #[test]
    fn resolve_vision_endpoint_returns_fast_native_no_vlm() {
        let cfg = GuiAgentConfig {
            backend: GuiAgentBackend::FastNative,
            ..Default::default()
        };
        let err = resolve_vision_endpoint(&cfg)
            .err()
            .expect("fast_native should return Err");
        assert!(
            err.starts_with("FAST_NATIVE_NO_VLM:"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn handle_control_action_set_backend_isolated() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = test_temp_dir("rhm-gui-set-backend");
        let prev = std::env::var_os("MESH_CONFIG_DIR");
        std::env::set_var("MESH_CONFIG_DIR", &dir);

        let res_fn = handle_control_action(&json!({
            "op": "set_backend",
            "backend": "fast_native",
            "activate": true
        }))
        .expect("set_backend fast_native");
        assert_eq!(
            res_fn.pointer("/snapshot/backend").and_then(Value::as_str),
            Some("fast_native")
        );
        assert_eq!(
            res_fn.pointer("/snapshot/enabled").and_then(Value::as_bool),
            Some(true)
        );

        let res_api = handle_control_action(&json!({
            "op": "set_backend",
            "backend": "api",
            "activate": false
        }))
        .expect("set_backend api");
        assert_eq!(
            res_api.pointer("/snapshot/backend").and_then(Value::as_str),
            Some("api")
        );
        assert_eq!(
            res_api
                .pointer("/snapshot/enabled")
                .and_then(Value::as_bool),
            Some(false)
        );

        let res_local = handle_control_action(&json!({
            "op": "set_backend",
            "backend": "local_hf"
        }))
        .expect("set_backend local_hf");
        assert_eq!(
            res_local
                .pointer("/snapshot/backend")
                .and_then(Value::as_str),
            Some("local_hf")
        );
        assert_eq!(
            res_local
                .pointer("/snapshot/enabled")
                .and_then(Value::as_bool),
            Some(false)
        );

        let err_invalid = handle_control_action(&json!({
            "op": "set_backend",
            "backend": "bogus_backend"
        }))
        .unwrap_err();
        assert!(
            err_invalid.contains("unknown backend"),
            "unexpected error: {err_invalid}"
        );

        match prev {
            Some(v) => std::env::set_var("MESH_CONFIG_DIR", v),
            None => std::env::remove_var("MESH_CONFIG_DIR"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_clamps_context_size_trims_storage_and_defaults_v1_json() {
        let mut cfg = GuiAgentConfig::default();
        cfg.local.context_size = 0;
        cfg.normalize();
        assert_eq!(cfg.local.context_size, 4096);

        cfg.local.context_size = 512;
        cfg.normalize();
        assert_eq!(cfg.local.context_size, 1024);

        cfg.local.context_size = 32768;
        cfg.normalize();
        assert_eq!(cfg.local.context_size, 8192);

        cfg.local.storage_dir = Some("   D:\\models  ".to_string());
        cfg.local.no_mmproj_offload = true;
        cfg.normalize();
        assert_eq!(cfg.local.storage_dir.as_deref(), Some("D:\\models"));

        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let roundtrip: GuiAgentConfig = serde_json::from_str(&serialized).expect("deserialize");
        assert!(roundtrip.local.no_mmproj_offload);
        assert_eq!(roundtrip.local.storage_dir.as_deref(), Some("D:\\models"));

        cfg.local.storage_dir = Some("   ".to_string());
        cfg.normalize();
        assert_eq!(cfg.local.storage_dir, None);

        // v1 JSON lacking newer fields should deserialize with sensible defaults.
        let v1_json = r#"{"schema_version":1,"enabled":true,"backend":"local_hf","local":{"repo_id":"org/repo","gguf_file":"model.gguf"}}"#;
        let mut v1_cfg: GuiAgentConfig = serde_json::from_str(v1_json).expect("deserialize v1");
        v1_cfg.normalize();
        assert_eq!(v1_cfg.local.context_size, DEFAULT_CONTEXT_SIZE);
        assert!(!v1_cfg.local.no_mmproj_offload);
        assert_eq!(v1_cfg.local.storage_dir, None);
        assert_eq!(v1_cfg.local.llama_port, DEFAULT_LLAMA_PORT);
    }

    #[test]
    fn estimated_peak_ram_uses_catalog_or_default_fallback() {
        let hw = HardwareProfile {
            total_ram_gb: 16.0,
            available_ram_gb: 10.0,
            available_commit_gb: 12.0,
            total_commit_gb: 24.0,
            free_disk_gb: 50.0,
            system_drive_free_gb: 20.0,
            storage_root: "D:\\rhm-models".to_string(),
            storage_source: "config".to_string(),
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            recommended_compute: "vulkan".to_string(),
        };

        let catalog = curated_model_catalog(&hw);
        let target = catalog
            .iter()
            .find(|m| m.id == "qwen3-vl-4b-q4km")
            .expect("qwen3-vl-4b-q4km in catalog");

        let mut cfg_cat = GuiAgentConfig::default();
        cfg_cat.local.catalog_id = Some(target.id.clone());
        assert_eq!(
            estimated_peak_ram_for_config(&cfg_cat, &hw),
            target.peak_ram_gb
        );

        let mut cfg_fallback = GuiAgentConfig::default();
        cfg_fallback.local.catalog_id = Some("nonexistent-model-id".to_string());
        cfg_fallback.local.repo_id = "nonexistent/repo".to_string();
        cfg_fallback.local.gguf_file = "missing.gguf".to_string();
        assert_eq!(estimated_peak_ram_for_config(&cfg_fallback, &hw), 5.0);
    }

    #[test]
    fn free_disk_gb_for_path_handles_nonexistent_drive_and_nonexistent_subdir() {
        let disks = Disks::new_with_refreshed_list();
        let existing_sub = std::env::temp_dir().join("rhm-nonexistent-subdir-check-12345");
        assert!(
            free_disk_gb_for_path(&existing_sub, &disks) > 0.0,
            "expected > 0.0 GB for nonexistent subdir on existing drive"
        );

        #[cfg(windows)]
        {
            let unused_drive =
                ('Q'..='Z').find(|letter| !Path::new(&format!("{letter}:\\")).exists());
            if let Some(letter) = unused_drive {
                let bogus = PathBuf::from(format!("{letter}:\\nonexistent\\models"));
                assert_eq!(
                    free_disk_gb_for_path(&bogus, &disks),
                    0.0,
                    "expected 0.0 GB for unmounted drive {letter}:"
                );
            }
        }
    }

    #[test]
    fn tool_definitions_include_plan_mode_and_steps_items() {
        let defs = gui_agent_tool_definitions();
        assert_eq!(defs.len(), 1);
        let def = &defs[0];
        assert_eq!(def.name, "gui_agent");
        assert!(def.description.contains("fast_native"));
        assert!(def.description.contains("needs_vision_from_planner"));
        assert!(def.description.contains("plan"));

        let modes = def
            .input_schema
            .pointer("/properties/mode/enum")
            .and_then(Value::as_array)
            .expect("mode enum");
        assert!(modes.iter().any(|v| v.as_str() == Some("plan")));

        let items_props = def
            .input_schema
            .pointer("/properties/steps/items/properties")
            .and_then(Value::as_object)
            .expect("steps.items.properties");
        for key in [
            "action",
            "query",
            "goal",
            "control_type",
            "button",
            "count",
            "allow_ocr",
            "allow_neural",
            "keys",
            "text",
            "ms",
            "timeout_ms",
            "verify_timeout_ms",
            "window",
            "command",
            "args",
            "expect_window",
            "expect_text",
            "expect_gone",
        ] {
            assert!(
                items_props.contains_key(key),
                "steps.items.properties missing '{key}'"
            );
        }
        assert!(
            def.input_schema.get("required").is_none(),
            "goal should not be unconditionally required when mode='plan' is supported"
        );
    }
}
