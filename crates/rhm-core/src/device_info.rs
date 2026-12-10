//! Cross-platform device telemetry for the `device_info` tool.
//!
//! One tool, several section collectors. On Android/Termux the collectors read
//! `getprop`, `/proc`, `/sys` and the Termux:API commands; on Windows, Linux
//! and macOS they use `sysinfo` plus the same `/proc` and `/sys` sources where
//! those exist. A section with no source for the current platform reports
//! `{"available": false, "reason": ...}` instead of fabricating a zero.
//!
//! The parsing helpers are deliberately pure so the interesting Android rules
//! (tenths-of-a-degree battery temperature, millidegree thermal zones, locale
//! tags, cell signal bars) are unit-testable without a phone.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sysinfo::{CpuRefreshKind, Disks, MemoryRefreshKind, Networks, RefreshKind, System};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;
use crate::termux_api;

/// Every section name accepted by the tool, in schema order.
pub const DEVICE_INFO_SECTIONS: &[&str] = &[
    "summary",
    "all",
    "device",
    "battery",
    "network",
    "locale",
    "time",
    "hardware",
    "storage",
    "cameras",
    "microphones",
    "sensors",
    "capabilities",
];

/// The individual collectors included by `section="all"`.
const DEVICE_SECTIONS: &[&str] = &[
    "device",
    "battery",
    "network",
    "locale",
    "time",
    "hardware",
    "storage",
    "cameras",
    "microphones",
    "sensors",
    "capabilities",
];

/// Sections that can wait on a command or a hardware probe.
const SLOW_SECTIONS: &[&str] = &["network", "cameras", "microphones", "sensors"];

const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const POWER_SUPPLY: &str = "/sys/class/power_supply";
const THERMAL_ROOT: &str = "/sys/class/thermal";

const MICROPHONE_FIX: &str = "Android does not expose capture-device enumeration to apps; \
grant the microphone permission to Termux:API and use `termux-microphone-record` to record";

/// How long one `device_info` snapshot stays reusable. Polling tools call the
/// same section repeatedly and every collector either shells out (`getprop`,
/// Termux:API) or re-queries hardware/network interfaces, so a few seconds of
/// reuse removes most of that cost while keeping battery/network readings
/// current for interactive use.
const DEVICE_INFO_CACHE_TTL: Duration = Duration::from_secs(15);
/// Upper bound on cached snapshots. Sections are a small closed set, but the
/// optional sensor name makes the key space unbounded, so evict expired and
/// then oldest entries instead of growing without limit.
const DEVICE_INFO_CACHE_MAX_ENTRIES: usize = 32;

// ---------------------------------------------------------------------------
// Tool definition and entry point
// ---------------------------------------------------------------------------

/// MCP definition for the single `device_info` tool.
pub fn device_info_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "device_info",
        description: "Device identity, battery, network, locale, time, hardware, storage, \
cameras, microphones, sensors and Termux:API capabilities. Use section=\"summary\" for a \
compact report and section=\"all\" for every collector.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "section": {
                    "type": "string",
                    "enum": DEVICE_INFO_SECTIONS,
                    "default": "summary"
                },
                "fresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Bypass any cached section result."
                },
                "refresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Force a fresh read, bypassing the short-lived snapshot cache. \
        `fresh` is an alias; `no_cache` bypasses the cache without updating it."
                },
                "no_cache": {
                    "type": "boolean",
                    "default": false,
                    "description": "Bypass the short-lived cache without overwriting the cached snapshot."
                },
                "quick": {
                    "type": "boolean",
                    "default": false,
                    "description": "Skip slower sections (network, cameras, microphones, \
        sensors) when collecting summary or all."
                },
                "sensor": {
                    "type": "string",
                    "description": "Optional sensor name to sample once with \
        `termux-sensor -s <name> -n 1` for sections sensors or all."
                }
            },
            "additionalProperties": false
        }),
    }]
}

/// Collect one device-info section.
pub fn device_info(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    // The policy is accepted for parity with the other node tools; device_info
    // is read-only and does not take a policy decision.
    let _ = policy;

    let section = parse_section(args)?;
    // `fresh` predates the cache and remains the compatibility spelling; the
    // request-facing aliases are accepted as well so callers can always force
    // a new OS read. `refresh` updates the cache with the new snapshot while
    // `no_cache` neither reads nor stores one.
    let refresh = bool_arg(args, "fresh") || bool_arg(args, "refresh");
    let no_cache = bool_arg(args, "no_cache");
    let quick = bool_arg(args, "quick");
    // Reject an unsafe sensor name before any Termux:API command can run. The
    // validator also rejects an empty value, so a present `sensor` must be a
    // usable name rather than being silently ignored.
    let sensor = args
        .get("sensor")
        .and_then(Value::as_str)
        .map(crate::device_actions::validate_sensor_name)
        .transpose()?;

    let termux = termux_api::is_termux_env();
    let cache_key = device_info_cache_key(&section, quick, sensor.as_deref(), termux);

    if !refresh && !no_cache {
        if let Some(cached) = device_info_cache_guard().get(&cache_key, Instant::now()) {
            return Ok(cached);
        }
    }

    let value = match section.as_str() {
        "summary" => collect_summary(termux, quick),
        "all" => collect_all(termux, quick, sensor.as_deref()),
        other => collect_section(other, termux, sensor.as_deref()),
    };

    if !no_cache {
        device_info_cache_guard().insert(cache_key, value.clone(), Instant::now());
    }

    Ok(value)
}

// ---------------------------------------------------------------------------
// Short-TTL snapshot cache
// ---------------------------------------------------------------------------

/// Request options that determine the content of a `device_info` snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DeviceInfoCacheKey {
    section: String,
    quick: bool,
    sensor: Option<String>,
    termux: bool,
}

fn device_info_cache_key(
    section: &str,
    quick: bool,
    sensor: Option<&str>,
    termux: bool,
) -> DeviceInfoCacheKey {
    DeviceInfoCacheKey {
        section: section.to_string(),
        quick,
        sensor: sensor.map(str::to_string),
        termux,
    }
}

struct CachedDeviceInfo {
    value: Value,
    stored_at: Instant,
}

impl CachedDeviceInfo {
    fn is_fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.stored_at) < DEVICE_INFO_CACHE_TTL
    }
}

#[derive(Default)]
struct DeviceInfoCache {
    entries: HashMap<DeviceInfoCacheKey, CachedDeviceInfo>,
}

impl DeviceInfoCache {
    fn get(&mut self, key: &DeviceInfoCacheKey, now: Instant) -> Option<Value> {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| !entry.is_fresh(now))
        {
            self.entries.remove(key);
        }
        self.entries.get(key).map(|entry| entry.value.clone())
    }

    fn insert(&mut self, key: DeviceInfoCacheKey, value: Value, now: Instant) {
        self.entries.retain(|_, entry| entry.is_fresh(now));
        if !self.entries.contains_key(&key) && self.entries.len() >= DEVICE_INFO_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.stored_at)
                .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            key,
            CachedDeviceInfo {
                value,
                stored_at: now,
            },
        );
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
    }
}

static DEVICE_INFO_CACHE: OnceLock<Mutex<DeviceInfoCache>> = OnceLock::new();

fn device_info_cache() -> &'static Mutex<DeviceInfoCache> {
    DEVICE_INFO_CACHE.get_or_init(|| Mutex::new(DeviceInfoCache::default()))
}

fn device_info_cache_guard() -> MutexGuard<'static, DeviceInfoCache> {
    device_info_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Drop every cached snapshot. Tests use this so a value cached by one test can
/// never be served to another (or hide a change made between calls).
#[cfg(test)]
fn clear_device_info_cache() {
    device_info_cache_guard().clear();
}

fn parse_section(args: &Value) -> Result<String, String> {
    let section = args
        .get("section")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|section| !section.is_empty())
        .unwrap_or("summary")
        .to_ascii_lowercase();

    if DEVICE_INFO_SECTIONS.contains(&section.as_str()) {
        Ok(section)
    } else {
        Err(format!(
            "unknown section {section:?}: use one of {}",
            DEVICE_INFO_SECTIONS.join(", ")
        ))
    }
}

fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn collect_all(termux: bool, quick: bool, sensor: Option<&str>) -> Value {
    let mut sections = Map::new();

    for &section in DEVICE_SECTIONS {
        if quick && SLOW_SECTIONS.contains(&section) {
            continue;
        }
        sections.insert(
            section.to_string(),
            collect_section(section, termux, sensor),
        );
    }

    sections.insert(
        "_meta".to_string(),
        json!({
            "termux": termux,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        }),
    );

    Value::Object(sections)
}

fn collect_section(section: &str, termux: bool, sensor: Option<&str>) -> Value {
    match section {
        "device" => {
            if termux {
                termux_device()
            } else {
                desktop_device()
            }
        }
        "battery" => {
            if termux {
                termux_battery()
            } else {
                desktop_battery()
            }
        }
        "network" => {
            if termux {
                termux_network()
            } else {
                desktop_network()
            }
        }
        "locale" => collect_locale(termux),
        "time" => collect_time(termux),
        "hardware" => {
            if termux {
                termux_hardware()
            } else {
                desktop_hardware()
            }
        }
        "storage" => collect_storage(termux),
        "cameras" => collect_cameras(termux),
        "microphones" => collect_microphones(termux),
        "sensors" => collect_sensors(termux, sensor),
        "capabilities" => {
            if termux {
                termux_capabilities()
            } else {
                desktop_capabilities()
            }
        }
        _ => unavailable("unknown device_info section", "device_info"),
    }
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

fn collect_summary(termux: bool, quick: bool) -> Value {
    let device = if termux {
        termux_device()
    } else {
        desktop_device()
    };
    let battery = if termux {
        termux_battery()
    } else {
        desktop_battery()
    };
    let hardware = if termux {
        termux_hardware()
    } else {
        desktop_hardware()
    };

    let mut sections: Vec<&str> = vec!["device", "battery", "hardware"];
    let mut lines: Vec<String> = Vec::new();

    let model = {
        let primary = block_str(&device, "model");
        if primary.is_empty() {
            block_str(&device, "name")
        } else {
            primary
        }
    };
    if !model.is_empty() {
        let manufacturer = block_str(&device, "manufacturer");
        if manufacturer.is_empty() {
            lines.push(format!("device: {model}"));
        } else {
            lines.push(format!("device: {manufacturer} {model}"));
        }
    }

    if termux {
        let release = block_str(&device, "android_release");
        let sdk = block_str(&device, "android_sdk");
        let mut os = String::from("Android");
        if !release.is_empty() {
            os.push(' ');
            os.push_str(release);
        }
        if !sdk.is_empty() {
            os.push_str(" (SDK ");
            os.push_str(sdk);
            os.push(')');
        }
        lines.push(format!("os: {os}"));
    } else {
        let os = {
            let long = block_str(&device, "long_os_version");
            if long.is_empty() {
                block_str(&device, "os_version")
            } else {
                long
            }
        };
        if !os.is_empty() {
            lines.push(format!("os: {os}"));
        }
    }

    if let Some(percent) = json_i64(battery.get("percent")) {
        let status = block_str(&battery, "status");
        if status.is_empty() {
            lines.push(format!("battery: {percent}%"));
        } else {
            lines.push(format!("battery: {percent}% {status}"));
        }
    } else {
        let reason = block_str(&battery, "reason");
        if !reason.is_empty() {
            lines.push(format!("battery: unavailable ({reason})"));
        }
    }

    let cpu = hardware.get("cpu");
    let cpu_model = cpu
        .and_then(|cpu| cpu.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cores = cpu
        .and_then(|cpu| cpu.get("cores"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !cpu_model.is_empty() {
        if cores > 0 {
            lines.push(format!("cpu: {cpu_model} ({cores} cores)"));
        } else {
            lines.push(format!("cpu: {cpu_model}"));
        }
    }

    let memory = hardware.get("memory");
    let total_mb = json_f64(memory.and_then(|memory| memory.get("total_mb"))).unwrap_or(0.0);
    let used_mb = json_f64(memory.and_then(|memory| memory.get("used_mb"))).unwrap_or(0.0);
    if total_mb > 0.0 {
        lines.push(format!(
            "memory: {:.0} MB used of {:.0} MB",
            used_mb, total_mb
        ));
    }

    if !quick {
        let network = if termux {
            termux_network()
        } else {
            desktop_network()
        };
        if network.get("available").and_then(Value::as_bool) == Some(true) {
            if let Some(signal) = network.get("signal").and_then(Value::as_str) {
                if !signal.is_empty() {
                    lines.push(format!("network: {signal}"));
                    sections.push("network");
                }
            }
        }
    }

    json!({
        "available": true,
        "source": "device_info summary",
        "device_class": block_str(&device, "device_class"),
        "lines": lines,
        "sections": sections,
        "device": device,
        "battery": battery,
        "hardware": hardware,
    })
}

// ---------------------------------------------------------------------------
// Device identity
// ---------------------------------------------------------------------------

fn termux_device() -> Value {
    let model_direct = getprop("ro.product.model");
    let model = if model_direct.is_empty() {
        getprop("ro.product.device")
    } else {
        model_direct
    };
    let device_name = getprop("ro.product.device");
    let characteristics = getprop("ro.build.characteristics");
    let device_class = if characteristics.to_ascii_lowercase().contains("tablet") {
        "tablet"
    } else {
        "phone"
    };
    let abi = {
        let abi = getprop("ro.product.cpu.abi");
        if abi.is_empty() {
            std::env::consts::ARCH.to_string()
        } else {
            abi
        }
    };

    json!({
        "available": true,
        "source": "getprop + termux-api",
        "device_class": device_class,
        "model": model,
        "device": device_name,
        "manufacturer": getprop("ro.product.manufacturer"),
        "android_release": getprop("ro.build.version.release"),
        "android_sdk": getprop("ro.build.version.sdk"),
        "characteristics": characteristics,
        "abi": abi,
        "termux_version": std::env::var("TERMUX_VERSION").unwrap_or_default(),
        "prefix": std::env::var("PREFIX").unwrap_or_default(),
        "termux_api": termux_api_summary(),
    })
}

fn desktop_device() -> Value {
    json!({
        "available": true,
        "source": "sysinfo + std::env::consts",
        "device_class": desktop_device_class(),
        "name": System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
        "os": std::env::consts::OS,
        "os_version": System::os_version().unwrap_or_default(),
        "long_os_version": System::long_os_version().unwrap_or_default(),
        "kernel_version": System::kernel_version().unwrap_or_default(),
        "host_name": System::host_name().unwrap_or_default(),
        "cpu_arch": System::cpu_arch(),
        "arch": std::env::consts::ARCH,
    })
}

fn termux_api_summary() -> Value {
    let installed = termux_api::MANDATORY_COMMANDS
        .iter()
        .all(|cmd| termux_api::command_exists(cmd));
    let missing: Vec<&str> = termux_api::REQUIRED_COMMANDS
        .iter()
        .copied()
        .filter(|cmd| !termux_api::command_exists(cmd))
        .collect();

    let mut block = json!({
        "installed": installed,
        "missing": missing,
        "source": "PATH + $PREFIX/bin",
    });
    if !installed {
        block["fix"] = json!(termux_api::TERMUX_API_FIX);
    }
    block
}

fn android_device_class() -> &'static str {
    let characteristics = getprop("ro.build.characteristics");
    if characteristics.to_ascii_lowercase().contains("tablet") {
        "tablet"
    } else {
        "phone"
    }
}

fn desktop_device_class() -> &'static str {
    if (cfg!(target_os = "linux") && linux_battery_present())
        || (cfg!(windows) && windows_battery_present())
        || (cfg!(target_os = "macos") && macos_battery_present())
    {
        "laptop"
    } else if cfg!(windows) || cfg!(target_os = "macos") || has_desktop_session() {
        "desktop"
    } else {
        "server"
    }
}

fn has_desktop_session() -> bool {
    [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
    ]
    .iter()
    .any(|key| {
        std::env::var(*key)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// Battery
// ---------------------------------------------------------------------------

fn termux_battery() -> Value {
    if let Some(found) = sysfs_battery_from_root(Path::new(POWER_SUPPLY)) {
        return found;
    }

    let result = termux_api::run_termux_json("termux-battery-status", &[], 4_000);
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = failure_reason(&result, "termux-battery-status did not answer");
        let fix = failure_fix(&result).unwrap_or_else(|| termux_api::TERMUX_API_FIX.to_string());
        return unavailable_with_fix(&reason, "termux-battery-status", &fix);
    }

    let data = result.get("data").cloned().unwrap_or(Value::Null);
    let Some(object) = data.as_object() else {
        return unavailable(
            "termux-battery-status returned no JSON object",
            "termux-battery-status",
        );
    };

    let percent = json_i64(object.get("percentage")).filter(|percent| (0..=100).contains(percent));
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let plugged = object
        .get("plugged")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    let charging = status == "charging"
        || status == "full"
        || (!plugged.is_empty() && plugged != "UNPLUGGED" && plugged != "0");

    json!({
        "available": true,
        "source": "termux-battery-status",
        "percent": percent,
        "status": status,
        "charging": charging,
        "plugged": if plugged.is_empty() { Value::Null } else { json!(plugged) },
        "temperature_c": object.get("temperature").cloned().unwrap_or(Value::Null),
        "voltage_mv": object.get("voltage").cloned().unwrap_or(Value::Null),
        "current_ma": object.get("current").cloned().unwrap_or(Value::Null),
        "health": object.get("health").cloned().unwrap_or(Value::Null),
        "cycle_count": object.get("cycle").cloned().unwrap_or(Value::Null),
    })
}

#[cfg(windows)]
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct SystemPowerStatus {
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
    system_status_flag: u8,
    battery_life_time: u32,
    battery_full_life_time: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemPowerStatus(lp_system_power_status: *mut SystemPowerStatus) -> i32;
}

#[cfg(windows)]
fn query_windows_power_status() -> Option<SystemPowerStatus> {
    let mut status = SystemPowerStatus::default();
    let ok = unsafe { GetSystemPowerStatus(&mut status) };
    if ok != 0 {
        Some(status)
    } else {
        None
    }
}

#[cfg(windows)]
fn windows_battery_present() -> bool {
    query_windows_power_status()
        .is_some_and(|s| (s.battery_flag & 128) == 0 && s.battery_life_percent != 255)
}

#[cfg(not(windows))]
fn windows_battery_present() -> bool {
    false
}

#[cfg(any(windows, test))]
fn windows_battery_from_status(
    ac_line_status: u8,
    battery_flag: u8,
    battery_life_percent: u8,
) -> Value {
    if (battery_flag & 128) != 0 && battery_life_percent == 255 {
        return unavailable("no system battery detected", "win32:GetSystemPowerStatus");
    }

    let percent = (battery_life_percent != 255 && battery_life_percent <= 100)
        .then_some(battery_life_percent);
    let is_charging = ac_line_status == 1 || (battery_flag & 8) != 0;
    let status = if (battery_flag & 8) != 0 {
        "charging"
    } else if ac_line_status == 1 && percent == Some(100) {
        "full"
    } else if ac_line_status == 1 {
        "charging"
    } else if ac_line_status == 0 {
        "discharging"
    } else {
        "unknown"
    };

    json!({
        "available": true,
        "source": "win32:GetSystemPowerStatus",
        "percent": percent,
        "is_charging": is_charging,
        "charging": is_charging,
        "status": status,
    })
}

#[cfg(windows)]
fn desktop_battery() -> Value {
    match query_windows_power_status() {
        Some(status) => windows_battery_from_status(
            status.ac_line_status,
            status.battery_flag,
            status.battery_life_percent,
        ),
        None => unavailable("GetSystemPowerStatus failed", "win32:GetSystemPowerStatus"),
    }
}

#[cfg(not(windows))]
fn desktop_battery() -> Value {
    if cfg!(target_os = "linux") {
        if let Some(found) = sysfs_battery_from_root(Path::new(POWER_SUPPLY)) {
            return found;
        }
        return unavailable("no BAT* device under /sys/class/power_supply", POWER_SUPPLY);
    }

    #[cfg(target_os = "macos")]
    {
        macos_battery()
    }

    #[cfg(not(target_os = "macos"))]
    unavailable(
        "battery telemetry is not provided by sysinfo on this platform",
        std::env::consts::OS,
    )
}

#[cfg(target_os = "macos")]
fn macos_battery_present() -> bool {
    let Some(output) = run_quick_command(
        "/usr/bin/pmset",
        &["-g", "batt"],
        std::time::Duration::from_millis(1_500),
    ) else {
        return false;
    };
    parse_pmset_batt(&output)
        .get("available")
        .and_then(Value::as_bool)
        == Some(true)
}

#[cfg(not(target_os = "macos"))]
fn macos_battery_present() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn macos_battery() -> Value {
    let Some(output) = run_quick_command(
        "/usr/bin/pmset",
        &["-g", "batt"],
        std::time::Duration::from_millis(2_000),
    ) else {
        return unavailable("pmset -g batt did not respond", "pmset");
    };
    parse_pmset_batt(&output)
}

/// Parse `/usr/bin/pmset -g batt` output into the `device_info` battery schema.
#[cfg(any(target_os = "macos", test))]
fn parse_pmset_batt(output: &str) -> Value {
    let power_source = output.lines().find_map(|line| {
        let start = line.find("Now drawing from '")?;
        let rest = &line[start + "Now drawing from '".len()..];
        let end = rest.find('\'')?;
        let source = rest[..end].trim();
        (!source.is_empty()).then(|| source.to_string())
    });

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if !line.contains("InternalBattery") {
            continue;
        }

        let after_dash = line.trim_start_matches('-').trim_start();
        let name = after_dash
            .split(|ch: char| ch.is_whitespace() || ch == '(')
            .find(|part| !part.is_empty())
            .unwrap_or("InternalBattery-0")
            .to_string();

        let stats_part = if let Some((_, rhs)) = line.split_once('\t') {
            rhs
        } else if let Some((_, rhs)) = line.split_once(')') {
            rhs
        } else {
            after_dash.strip_prefix(&name).unwrap_or(after_dash)
        };

        let mut segments = stats_part.split(';').map(str::trim);
        let percent = segments.next().and_then(|seg| {
            let digits = seg.strip_suffix('%').unwrap_or(seg).trim();
            digits
                .parse::<i64>()
                .ok()
                .filter(|value| (0..=100).contains(value))
        });

        let Some(percent) = percent else {
            continue;
        };

        let raw_status = segments.next().unwrap_or("");
        let status_clean = raw_status
            .split("present:")
            .next()
            .unwrap_or(raw_status)
            .trim()
            .to_ascii_lowercase();
        let status = if status_clean.is_empty() {
            "unknown".to_string()
        } else {
            status_clean
        };

        let charging = matches!(status.as_str(), "charging" | "finishing charge");

        return json!({
            "available": true,
            "source": "pmset",
            "name": name,
            "percent": percent,
            "status": status,
            "charging": charging,
            "power_source": power_source,
        });
    }

    if let Some(power_source) = power_source {
        return json!({
            "available": false,
            "reason": "no internal battery detected",
            "source": "pmset",
            "power_source": power_source,
        });
    }

    unavailable("no internal battery detected", "pmset")
}

fn linux_battery_present() -> bool {
    let Ok(entries) = fs::read_dir(POWER_SUPPLY) else {
        return false;
    };
    entries.filter_map(|entry| entry.ok()).any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .to_uppercase()
            .starts_with("BAT")
            && entry.path().join("capacity").is_file()
    })
}

/// Parse one `/sys/class/power_supply/<name>` directory.
///
/// The capacity file is mandatory: a directory without it (USB, AC, wireless)
/// is a power supply, not the battery. Temperatures are tenths of a degree,
/// voltages microvolts and currents microamps, matching the Android sysfs ABI.
fn parse_sysfs_battery_dir(directory: &Path) -> Option<Value> {
    let capacity = read_int_file(&directory.join("capacity"))?;
    if !(0..=100).contains(&capacity) {
        return None;
    }

    let status = read_text(&directory.join("status")).to_ascii_lowercase();
    let status = if status.is_empty() {
        "unknown".to_string()
    } else {
        status
    };
    let name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "battery".to_string());
    let source = format!("sysfs:{name}");
    let charging = status == "charging" || status == "full";

    let mut block = json!({
        "available": true,
        "source": source,
        "name": name,
        "percent": capacity,
        "status": status,
        "charging": charging,
    });

    if let Some(temperature) = read_int_file(&directory.join("temp")) {
        block["temperature_c"] = json!(round1(temperature as f64 / 10.0));
    }
    if let Some(voltage) = read_int_file(&directory.join("voltage_now")) {
        block["voltage_v"] = json!(round3(voltage as f64 / 1_000_000.0));
    }
    if let Some(current) = read_int_file(&directory.join("current_now")) {
        block["current_a"] = json!(round3(current as f64 / 1_000_000.0));
    }

    Some(block)
}

fn sysfs_battery_from_root(root: &Path) -> Option<Value> {
    let mut entries: Vec<_> = fs::read_dir(root)
        .ok()?
        .filter_map(|entry| entry.ok())
        .collect();
    entries.sort_by_key(|entry| entry.file_name());

    let mut best: Option<Value> = None;
    let mut best_percent = i64::MIN;

    for entry in entries {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(candidate) = parse_sysfs_battery_dir(&path) else {
            continue;
        };
        let percent = json_i64(candidate.get("percent")).unwrap_or(i64::MIN);
        if best.is_none() || percent > best_percent {
            best_percent = percent;
            best = Some(candidate);
        }
    }

    best
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

fn termux_network() -> Value {
    let interfaces = parse_proc_net_dev(&read_file("/proc/net/dev"));
    let (wifi, wifi_error) = termux_wifi();
    let (cellular, cellular_error) = termux_cellular();
    let signal = signal_summary(&wifi, &cellular, &interfaces);
    let interface_count = interfaces.len();
    let wifi_missing = wifi.is_null();
    let cellular_missing = cellular.is_null();

    if interface_count == 0 && wifi_missing && cellular_missing {
        let mut block = unavailable(
            "no network interface could be inspected",
            "proc/net/dev + termux-api",
        );
        block["signal"] = json!(signal);
        block["cellular"] = Value::Null;
        if let Some(reason) = wifi_error {
            block["wifi_reason"] = json!(reason);
        }
        if let Some(reason) = cellular_error {
            block["cellular_reason"] = json!(reason);
        }
        return block;
    }

    let mut block = json!({
        "available": true,
        "source": "proc/net/dev + termux-api",
        "interface_count": interface_count,
        "interfaces": interfaces,
        "wifi": wifi,
        "cellular": cellular,
        "signal": signal,
    });

    if let Some(reason) = wifi_error {
        block["wifi_reason"] = json!(reason);
    }
    if let Some(reason) = cellular_error {
        block["cellular_reason"] = json!(reason);
    }

    block
}

fn desktop_network() -> Value {
    let networks = Networks::new_with_refreshed_list();
    let mut interfaces: Vec<Value> = Vec::new();

    for (name, data) in networks.list() {
        let mac = data.mac_address();
        interfaces.push(json!({
            "name": name,
            "kind": interface_kind(name),
            "rx_bytes": data.total_received(),
            "tx_bytes": data.total_transmitted(),
            "mac_address": if mac.is_unspecified() { String::new() } else { mac.to_string() },
        }));
    }

    interfaces.sort_by(|left, right| block_str(left, "name").cmp(block_str(right, "name")));

    if interfaces.is_empty() {
        return unavailable(
            "no network interface could be inspected",
            "sysinfo::Networks",
        );
    }

    let interface_count = interfaces.len();
    let signal = interfaces
        .first()
        .and_then(|interface| interface.get("name"))
        .and_then(Value::as_str)
        .map(|name| format!("{name} interface"))
        .unwrap_or_else(|| "unknown".to_string());

    json!({
        "available": true,
        "source": "sysinfo::Networks",
        "interface_count": interface_count,
        "interfaces": interfaces,
        "cellular": Value::Null,
        "signal": signal,
    })
}

fn interface_kind(name: &str) -> &'static str {
    let lowered = name.to_ascii_lowercase();

    if lowered == "lo" || lowered.starts_with("lo:") {
        "loopback"
    } else if lowered.starts_with("wlan")
        || lowered.starts_with("wlp")
        || lowered.starts_with("wifi")
        || lowered.starts_with("wl")
    {
        "wifi"
    } else if lowered.starts_with("rmnet")
        || lowered.starts_with("ccmni")
        || lowered.starts_with("pdp")
        || lowered.starts_with("wwan")
        || lowered.starts_with("usb0")
        || lowered.starts_with("rndis")
    {
        "cellular"
    } else if lowered.starts_with("eth")
        || lowered.starts_with("en")
        || lowered.starts_with("eno")
        || lowered.starts_with("enp")
        || lowered.starts_with("ens")
    {
        "ethernet"
    } else if lowered.starts_with("tun")
        || lowered.starts_with("tap")
        || lowered.starts_with("wg")
        || lowered.starts_with("utun")
        || lowered.starts_with("ppp")
    {
        "vpn"
    } else if lowered.starts_with("docker")
        || lowered.starts_with("veth")
        || lowered.starts_with("br-")
        || lowered.starts_with("virbr")
    {
        "virtual"
    } else {
        "other"
    }
}

/// Parse `/proc/net/dev` into `{name, rx_bytes, tx_bytes}` rows.
fn parse_proc_net_dev(text: &str) -> Vec<Value> {
    let mut rows = Vec::new();

    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.contains('|') || name.eq_ignore_ascii_case("face") {
            continue;
        }

        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 9 {
            continue;
        }
        let Ok(rx_bytes) = fields[0].parse::<u64>() else {
            continue;
        };
        let Ok(tx_bytes) = fields[8].parse::<u64>() else {
            continue;
        };

        rows.push(json!({
            "name": name,
            "rx_bytes": rx_bytes,
            "tx_bytes": tx_bytes,
        }));
    }

    rows
}

fn termux_wifi() -> (Value, Option<String>) {
    let result = termux_api::run_termux_json("termux-wifi-connectioninfo", &[], 4_000);
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return (
            Value::Null,
            Some(failure_reason(
                &result,
                "termux-wifi-connectioninfo did not answer",
            )),
        );
    }

    let data = result.get("data").cloned().unwrap_or(Value::Null);
    let Some(object) = data.as_object() else {
        return (
            Value::Null,
            Some("termux-wifi-connectioninfo returned no JSON object".to_string()),
        );
    };

    let rssi = json_i64(object.get("rssi")).filter(|rssi| !matches!(*rssi, 0 | -1 | -127));
    let mut ssid = object
        .get("ssid")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ssid.eq_ignore_ascii_case("<unknown ssid>") || ssid.eq_ignore_ascii_case("unknown") {
        ssid.clear();
    }

    let frequency = object
        .get("frequency_mhz")
        .cloned()
        .or_else(|| object.get("frequency").cloned())
        .unwrap_or(Value::Null);

    (
        json!({
            "ssid": ssid,
            "bssid": object.get("bssid").cloned().unwrap_or(Value::Null),
            "rssi_dbm": rssi,
            "frequency_mhz": frequency,
            "link_speed_mbps": object.get("link_speed_mbps").cloned().unwrap_or(Value::Null),
            "ip": object.get("ip").cloned().unwrap_or(Value::Null),
            "network_id": object.get("network_id").cloned().unwrap_or(Value::Null),
        }),
        None,
    )
}

fn termux_cellular() -> (Value, Option<String>) {
    let device = termux_api::run_termux_json("termux-telephony-deviceinfo", &[], 4_000);
    let cells = termux_api::run_termux_json("termux-telephony-cellinfo", &[], 5_000);

    let mut block = Map::new();
    let mut errors: Vec<String> = Vec::new();

    if device.get("ok").and_then(Value::as_bool) == Some(true) {
        if let Some(object) = device.get("data").and_then(Value::as_object) {
            let operator = object
                .get("network_operator_name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| object.get("sim_operator_name").and_then(Value::as_str))
                .unwrap_or("");
            block.insert("operator".to_string(), json!(operator));
            block.insert(
                "network_type".to_string(),
                object
                    .get("network_type")
                    .cloned()
                    .unwrap_or_else(|| json!("")),
            );
            block.insert(
                "roaming".to_string(),
                object
                    .get("network_roaming")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            block.insert(
                "data_state".to_string(),
                object.get("data_state").cloned().unwrap_or(Value::Null),
            );
            block.insert(
                "sim_state".to_string(),
                object.get("sim_state").cloned().unwrap_or(Value::Null),
            );
        } else {
            errors.push("termux-telephony-deviceinfo returned no JSON object".to_string());
        }
    } else {
        errors.push(failure_reason(
            &device,
            "termux-telephony-deviceinfo did not answer",
        ));
    }

    if cells.get("ok").and_then(Value::as_bool) == Some(true) {
        let data = cells.get("data").cloned().unwrap_or(Value::Null);
        if let Some((signal_dbm, level)) = parse_cellinfo_signal(&data) {
            block.insert("signal_dbm".to_string(), json!(signal_dbm));
            block.insert("level".to_string(), json!(level));
        }
        block.insert("cells_seen".to_string(), json!(cellinfo_count(&data)));
    } else {
        errors.push(failure_reason(
            &cells,
            "termux-telephony-cellinfo did not answer",
        ));
    }

    let error = if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    };

    if block.is_empty() {
        (Value::Null, error)
    } else {
        (Value::Object(block), error)
    }
}

/// Android's 0..=4 bars, derived the way the framework does it for LTE.
fn cell_level(dbm: i64) -> u8 {
    if dbm >= -85 {
        4
    } else if dbm >= -95 {
        3
    } else if dbm >= -105 {
        2
    } else if dbm >= -115 {
        1
    } else {
        0
    }
}

/// Best registered cell's `(dBm, level)`, or `None` when no signal was reported.
fn parse_cellinfo_signal(value: &Value) -> Option<(i64, u8)> {
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![value],
        _ => return None,
    };
    if items.is_empty() {
        return None;
    }

    let registered: Vec<&Value> = items
        .iter()
        .copied()
        .filter(|cell| cell.get("registered").and_then(Value::as_bool) == Some(true))
        .collect();
    let pool: &[&Value] = if registered.is_empty() {
        &items
    } else {
        &registered
    };

    let mut best_dbm: Option<i64> = None;
    let mut best_level: Option<u8> = None;

    for cell in pool {
        for key in ["dbm", "rsrp", "rssi"] {
            if let Some(dbm) = json_i64(cell.get(key)) {
                if (-160..0).contains(&dbm) {
                    best_dbm = Some(best_dbm.map_or(dbm, |current| current.max(dbm)));
                    break;
                }
            }
        }

        if let Some(level) = json_i64(cell.get("level")) {
            if (0..=4).contains(&level) {
                let level = level as u8;
                best_level = Some(best_level.map_or(level, |current| current.max(level)));
            }
        }
    }

    let dbm = best_dbm?;
    Some((dbm, best_level.unwrap_or_else(|| cell_level(dbm))))
}

fn cellinfo_count(value: &Value) -> usize {
    match value {
        Value::Array(items) => items.len(),
        Value::Object(_) => 1,
        _ => 0,
    }
}

fn signal_summary(wifi: &Value, cellular: &Value, interfaces: &[Value]) -> String {
    if let Some(rssi) = json_i64(wifi.get("rssi_dbm")) {
        let ssid = block_str(wifi, "ssid");
        let ssid = if ssid.is_empty() { "(hidden)" } else { ssid };
        return format!("wifi {ssid} {rssi} dBm");
    }

    if let Some(dbm) = json_i64(cellular.get("signal_dbm")) {
        let operator = block_str(cellular, "operator");
        let operator = if operator.is_empty() {
            "cellular"
        } else {
            operator
        };
        let network_type = block_str(cellular, "network_type");
        let network_type = if network_type.is_empty() {
            String::new()
        } else {
            format!(" {network_type}")
        };
        let level = json_i64(cellular.get("level"))
            .map(|level| format!(" (level {level})"))
            .unwrap_or_default();
        return format!("{operator}{network_type} {dbm} dBm{level}");
    }

    if let Some(name) = interfaces
        .first()
        .and_then(|interface| interface.get("name"))
        .and_then(Value::as_str)
    {
        return format!("{name} interface");
    }

    "unknown".to_string()
}

// ---------------------------------------------------------------------------
// Locale and time
// ---------------------------------------------------------------------------

fn collect_locale(termux: bool) -> Value {
    let env_value = first_env(&["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"]);
    let android_value = if termux {
        let primary = getprop("persist.sys.locale");
        if primary.is_empty() {
            getprop("ro.product.locale")
        } else {
            primary
        }
    } else {
        String::new()
    };

    let (raw, source) = if !env_value.is_empty() {
        (env_value, "env")
    } else if !android_value.is_empty() {
        (android_value, "getprop")
    } else {
        return unavailable(
            "no locale environment variable is set",
            if termux { "getprop + env" } else { "env" },
        );
    };

    let Some((language, region)) = parse_locale_tag(&raw) else {
        return unavailable(
            &format!("could not parse locale {raw:?}"),
            if source == "env" {
                "env"
            } else {
                "getprop + env"
            },
        );
    };

    json!({
        "available": true,
        "source": source,
        "language": language,
        "region": region,
        "languages": parse_language_list(&raw),
        "raw": raw,
    })
}

/// Parse `en-US`, `en_US.UTF-8`, `zh-Hans-CN` or `fr` into language + region.
fn parse_locale_tag(tag: &str) -> Option<(String, String)> {
    let first = tag
        .trim()
        .split([':', ';', ','])
        .next()
        .unwrap_or("")
        .trim();
    if first.is_empty() {
        return None;
    }

    let base = first.split(['.', '@']).next().unwrap_or(first);
    let parts: Vec<&str> = base
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .collect();

    let language = parts.first()?.to_ascii_lowercase();
    if !(2..=3).contains(&language.len())
        || !language
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        return None;
    }

    let region = parts
        .iter()
        .skip(1)
        .find_map(|part| {
            if part.len() == 2
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphabetic())
            {
                Some(part.to_ascii_uppercase())
            } else if part.len() == 3 && part.chars().all(|character| character.is_ascii_digit()) {
                Some((*part).to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();

    Some((language, region))
}

fn parse_language_list(raw: &str) -> Vec<String> {
    let mut languages: Vec<String> = Vec::new();
    for part in raw.split([':', ';', ',']) {
        if let Some((language, _region)) = parse_locale_tag(part) {
            if !languages.contains(&language) {
                languages.push(language);
            }
        }
    }
    languages
}

fn collect_time(termux: bool) -> Value {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let iso = format_utc_iso8601(epoch);

    let timezone = if termux {
        let android_timezone = getprop("persist.sys.timezone");
        if android_timezone.is_empty() {
            std::env::var("TZ").unwrap_or_default()
        } else {
            android_timezone
        }
    } else {
        std::env::var("TZ").unwrap_or_default()
    };
    let utc_offset = utc_offset_value(&timezone);

    json!({
        "available": true,
        "source": if termux { "getprop + SystemTime" } else { "SystemTime + env" },
        "epoch": epoch,
        "utc": iso.clone(),
        "iso8601": iso,
        "timezone": timezone,
        "utc_offset": utc_offset,
    })
}

/// `+0000` only when the detected zone really is UTC; otherwise the offset is
/// unknown (it is not safe to infer one), so it is reported as JSON null.
fn utc_offset_value(timezone: &str) -> Value {
    let zone = timezone.trim();
    let is_utc = [
        "UTC",
        "Etc/UTC",
        "GMT",
        "Etc/GMT",
        "Z",
        "UTC+0",
        "UTC+00:00",
    ]
    .iter()
    .any(|utc| zone.eq_ignore_ascii_case(utc));

    if is_utc {
        json!("+0000")
    } else {
        Value::Null
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` using pure std calendar math.
fn format_utc_iso8601(epoch_seconds: i64) -> String {
    let days = epoch_seconds.div_euclid(86_400);
    let seconds_of_day = epoch_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + if month <= 2 { 1 } else { 0 };

    (year, month as u32, day as u32)
}

// ---------------------------------------------------------------------------
// Hardware
// ---------------------------------------------------------------------------

fn termux_hardware() -> Value {
    let system = sysinfo_snapshot();
    let cpu = cpu_json(&system);
    let cpuinfo_model = read_cpuinfo_model();
    let sysinfo_brand = block_str(&cpu, "brand").to_string();
    let model = cpuinfo_model.unwrap_or_else(|| sysinfo_brand.clone());

    let memory = read_linux_meminfo().unwrap_or_else(|| sysinfo_memory_json(&system));
    let thermal = read_thermal_zones();

    let mut block = json!({
        "available": true,
        "source": "/proc + /sys + getprop + sysinfo",
        "cpu": {
            "model": model,
            "brand": sysinfo_brand,
            "cores": cpu.get("cores").cloned().unwrap_or_else(|| json!(0)),
            "physical_cores": cpu.get("physical_cores").cloned().unwrap_or_else(|| json!(0)),
            "frequency_mhz": cpu.get("frequency_mhz").cloned().unwrap_or_else(|| json!(0)),
        },
        "soc_model": getprop("ro.soc.model"),
        "board_platform": getprop("ro.board.platform"),
        "hardware": getprop("ro.hardware"),
        "memory": memory,
        "load": load_json(),
    });

    if !thermal.is_empty() {
        block["thermal"] = json!(thermal);
    }

    block
}

fn desktop_hardware() -> Value {
    let system = sysinfo_snapshot();
    let cpu = cpu_json(&system);
    let memory = sysinfo_memory_json(&system);

    let mut block = json!({
        "available": true,
        "source": "sysinfo",
        "cpu": cpu,
        "memory": memory,
        "load": load_json(),
    });

    if cfg!(target_os = "linux") {
        if let Some(meminfo) = read_linux_meminfo() {
            block["proc_meminfo"] = meminfo;
        }
        let thermal = read_thermal_zones();
        if !thermal.is_empty() {
            block["thermal"] = json!(thermal);
        }
    }

    #[cfg(target_os = "macos")]
    if let Some((_, thermal)) = read_macos_thermal() {
        block["thermal"] = thermal;
    }

    block
}

fn sysinfo_snapshot() -> System {
    System::new_with_specifics(
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_frequency())
            .with_memory(MemoryRefreshKind::everything()),
    )
}

fn cpu_json(system: &System) -> Value {
    let cores = match system.cpus().len() {
        0 => std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(0),
        count => count,
    };
    let physical_cores = system.physical_core_count().unwrap_or(cores);
    let first = system.cpus().first();
    let brand = first
        .map(|cpu| cpu.brand().to_string())
        .filter(|brand| !brand.trim().is_empty())
        .unwrap_or_else(System::cpu_arch);
    let frequency_mhz = first.map(|cpu| cpu.frequency()).unwrap_or(0);
    let frequencies_mhz: Vec<u64> = system.cpus().iter().map(|cpu| cpu.frequency()).collect();

    json!({
        "model": brand.clone(),
        "brand": brand,
        "cores": cores,
        "physical_cores": physical_cores,
        "frequency_mhz": frequency_mhz,
        "frequencies_mhz": frequencies_mhz,
    })
}

fn load_json() -> Value {
    if cfg!(windows) {
        return json!({
            "available": false,
            "reason": "load average is not available on Windows",
        });
    }

    let load = System::load_average();
    json!({
        "1m": round2(load.one),
        "5m": round2(load.five),
        "15m": round2(load.fifteen),
    })
}

fn sysinfo_memory_json(system: &System) -> Value {
    let total_bytes = system.total_memory();
    if total_bytes == 0 {
        return unavailable("sysinfo did not report total memory", "sysinfo");
    }

    let available_bytes = system.available_memory().min(total_bytes);
    let used_bytes = total_bytes.saturating_sub(available_bytes);

    let total_mb = total_bytes as f64 / MIB;
    let available_mb = available_bytes as f64 / MIB;
    let used_mb = used_bytes as f64 / MIB;

    let swap_total_bytes = system.total_swap();
    let swap_free_bytes = system.free_swap();
    let swap_used_bytes = swap_total_bytes.saturating_sub(swap_free_bytes);

    json!({
        "total_mb": round1(total_mb),
        "used_mb": round1(used_mb),
        "free_mb": round1(available_mb),
        "available_mb": round1(available_mb),
        "used_pct": percent(used_mb, total_mb),
        "total_bytes": total_bytes,
        "used_bytes": used_bytes,
        "available_bytes": available_bytes,
        "swap_total_mb": round1(swap_total_bytes as f64 / MIB),
        "swap_free_mb": round1(swap_free_bytes as f64 / MIB),
        "swap_used_mb": round1(swap_used_bytes as f64 / MIB),
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct MemInfo {
    total_kb: u64,
    free_kb: u64,
    available_kb: u64,
    buffers_kb: u64,
    cached_kb: u64,
    swap_total_kb: u64,
    swap_free_kb: u64,
}

/// Parse Linux `/proc/meminfo`. Values are in kB, exactly as the kernel prints.
fn parse_meminfo(text: &str) -> MemInfo {
    let mut info = MemInfo::default();

    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);

        match key.trim() {
            "MemTotal" => info.total_kb = value,
            "MemFree" => info.free_kb = value,
            "MemAvailable" => info.available_kb = value,
            "Buffers" => info.buffers_kb = value,
            "Cached" => info.cached_kb = value,
            "SwapTotal" => info.swap_total_kb = value,
            "SwapFree" => info.swap_free_kb = value,
            _ => {}
        }
    }

    if info.available_kb == 0 {
        info.available_kb = info
            .free_kb
            .saturating_add(info.buffers_kb)
            .saturating_add(info.cached_kb);
    }
    if info.total_kb > 0 {
        info.available_kb = info.available_kb.min(info.total_kb);
    }

    info
}

fn meminfo_json(info: &MemInfo) -> Value {
    let total_mb = info.total_kb as f64 / 1024.0;
    let available_mb = info.available_kb as f64 / 1024.0;
    let used_mb = (total_mb - available_mb).max(0.0);
    let swap_total_mb = info.swap_total_kb as f64 / 1024.0;
    let swap_free_mb = info.swap_free_kb as f64 / 1024.0;
    let swap_used_mb = (swap_total_mb - swap_free_mb).max(0.0);

    json!({
        "total_mb": round1(total_mb),
        "used_mb": round1(used_mb),
        "free_mb": round1(available_mb),
        "available_mb": round1(available_mb),
        "used_pct": percent(used_mb, total_mb),
        "swap_total_mb": round1(swap_total_mb),
        "swap_free_mb": round1(swap_free_mb),
        "swap_used_mb": round1(swap_used_mb),
    })
}

fn read_linux_meminfo() -> Option<Value> {
    let text = read_file("/proc/meminfo");
    if text.is_empty() {
        return None;
    }
    let info = parse_meminfo(&text);
    if info.total_kb == 0 {
        return None;
    }
    Some(meminfo_json(&info))
}

fn read_cpuinfo_model() -> Option<String> {
    parse_cpu_model(&read_file("/proc/cpuinfo"))
}

/// Read the first meaningful model line from `/proc/cpuinfo`.
///
/// Numeric values are skipped so `processor : 0` cannot become a CPU model;
/// an ARM board's `Hardware` / `Processor` line is accepted as a fallback.
fn parse_cpu_model(cpuinfo: &str) -> Option<String> {
    for line in cpuinfo.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if value.is_empty() || value.chars().all(|character| character.is_ascii_digit()) {
            continue;
        }
        if matches!(
            key.as_str(),
            "model name" | "hardware" | "processor" | "cpu model" | "model"
        ) {
            return Some(value.to_string());
        }
    }
    None
}

fn read_thermal_zones() -> Vec<Value> {
    let Ok(entries) = fs::read_dir(THERMAL_ROOT) else {
        return Vec::new();
    };

    let mut rows: Vec<(f64, Value)> = Vec::new();

    for entry in entries.filter_map(|entry| entry.ok()) {
        let directory = entry.path();
        let directory_name = entry.file_name().to_string_lossy().into_owned();
        if !directory_name.starts_with("thermal_zone") {
            continue;
        }

        let Some(raw) = read_int_file(&directory.join("temp")) else {
            continue;
        };
        let zone_type = read_text(&directory.join("type"));
        let label = if zone_type.is_empty() {
            directory_name.clone()
        } else {
            zone_type.clone()
        };

        let Some(celsius) = parse_thermal_millidegrees(&label, raw) else {
            continue;
        };

        rows.push((
            celsius,
            json!({
                "zone": directory_name,
                "name": label,
                "celsius": celsius,
            }),
        ));
    }

    rows.sort_by(|left, right| right.0.total_cmp(&left.0));
    rows.into_iter().take(8).map(|(_, row)| row).collect()
}

/// Turn one thermal-zone reading into Celsius, or reject it.
///
/// Most Android zones report millidegrees (`38300` = 38.3 C) and a few report
/// plain degrees. Level counters (`lvl`, `bcl`) are small integers, not
/// temperatures, and a disconnected sensor reports `-273000` (absolute zero).
/// The plausibility window separates all of these from a real reading.
fn parse_thermal_millidegrees(label: &str, raw: i64) -> Option<f64> {
    let lowered = label.to_ascii_lowercase();
    if lowered.contains("lvl") || lowered.contains("bcl") {
        return None;
    }
    if raw == -273_000 {
        return None;
    }

    let celsius = if raw.unsigned_abs() > 1_000 {
        raw as f64 / 1_000.0
    } else {
        raw as f64
    };

    if !(-50.0..=150.0).contains(&celsius) {
        return None;
    }

    Some(round1(celsius))
}

/// Parse `/usr/bin/pmset -g therm` output into a structured thermal summary.
///
/// Returns `None` when the output contains only errors (for example `0xe00002bc`
/// on Apple Silicon hosts) or no recognizable thermal state.
#[cfg(any(target_os = "macos", test))]
fn parse_pmset_therm(output: &str) -> Option<Value> {
    let mut cpu_speed_limit: Option<i64> = None;
    let mut scheduler_limit: Option<i64> = None;
    let mut thermal_level: Option<i64> = None;
    let mut available_cpus: Option<i64> = None;
    let mut no_thermal_warning = false;
    let mut no_performance_warning = false;
    let mut has_warning_message = false;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("Error:") {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("no thermal warning level") {
            no_thermal_warning = true;
            continue;
        }
        if lower.contains("no performance warning level") {
            no_performance_warning = true;
            continue;
        }
        if lower.contains("thermal warning") {
            has_warning_message = true;
            continue;
        }

        if let Some((key, val)) = line.split_once('=') {
            let key_norm = key.trim().to_ascii_lowercase();
            let parsed = val
                .split_whitespace()
                .next()
                .and_then(|tok| tok.parse::<i64>().ok());
            let Some(num) = parsed else {
                continue;
            };
            match key_norm.as_str() {
                "cpu_speed_limit" => cpu_speed_limit = Some(num),
                "scheduler_limit" | "cpu_scheduler_limit" => scheduler_limit = Some(num),
                "thermal_level" => thermal_level = Some(num),
                "cpu_available_cpus" => available_cpus = Some(num),
                _ => {}
            }
        }
    }

    if cpu_speed_limit.is_none()
        && scheduler_limit.is_none()
        && thermal_level.is_none()
        && available_cpus.is_none()
        && !no_thermal_warning
        && !no_performance_warning
        && !has_warning_message
    {
        return None;
    }

    let state = if cpu_speed_limit.is_some_and(|v| v < 100)
        || scheduler_limit.is_some_and(|v| v < 100)
        || has_warning_message
    {
        "throttled"
    } else if thermal_level.is_some_and(|v| v > 0) {
        "elevated"
    } else {
        "normal"
    };

    let mut obj = Map::new();
    obj.insert("state".to_string(), json!(state));
    if let Some(v) = cpu_speed_limit {
        obj.insert("cpu_speed_limit".to_string(), json!(v));
    }
    if let Some(v) = scheduler_limit {
        obj.insert("scheduler_limit".to_string(), json!(v));
    }
    if let Some(v) = thermal_level {
        obj.insert("thermal_level".to_string(), json!(v));
    }
    if let Some(v) = available_cpus {
        obj.insert("available_cpus".to_string(), json!(v));
    }
    if no_thermal_warning {
        obj.insert("thermal_warning".to_string(), json!(false));
    } else if has_warning_message {
        obj.insert("thermal_warning".to_string(), json!(true));
    }
    if no_performance_warning {
        obj.insert("performance_warning".to_string(), json!(false));
    }
    Some(Value::Object(obj))
}

#[cfg(target_os = "macos")]
fn read_macos_thermal() -> Option<(&'static str, Value)> {
    let timeout = std::time::Duration::from_millis(2_000);
    if let Some(out) = run_quick_command("/usr/bin/pmset", &["-g", "therm"], timeout) {
        if let Some(parsed) = parse_pmset_therm(&out) {
            return Some(("pmset -g therm", parsed));
        }
    }
    if let Some(out) = run_quick_command(
        "/usr/sbin/sysctl",
        &["-n", "machdep.xcpm.cpu_thermal_level"],
        timeout,
    ) {
        if let Ok(level) = out.trim().parse::<i64>() {
            let state = if level > 0 { "elevated" } else { "normal" };
            return Some((
                "sysctl:machdep.xcpm.cpu_thermal_level",
                json!({
                    "state": state,
                    "cpu_thermal_level": level,
                }),
            ));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn run_quick_command(program: &str, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Storage and media
// ---------------------------------------------------------------------------

fn collect_storage(termux: bool) -> Value {
    let disks = disk_entries();

    if termux {
        let shared_path = shared_storage_path();
        let shared = shared_path.is_dir();
        let disk_count = disks.len();
        let mut block = json!({
            "available": true,
            "source": "sysinfo::Disks + termux storage",
            "disk_count": disk_count,
            "disks": disks,
            "shared": shared,
            "shared_path": display_path(&shared_path),
            "prefix": std::env::var("PREFIX").unwrap_or_default(),
        });
        if !shared {
            block["shared_fix"] = json!(termux_api::TERMUX_STORAGE_FIX);
        }
        return block;
    }

    let disk_count = disks.len();
    if disk_count == 0 {
        return unavailable("no mounted filesystem could be inspected", "sysinfo::Disks");
    }

    json!({
        "available": true,
        "source": "sysinfo::Disks",
        "disk_count": disk_count,
        "disks": disks,
    })
}

fn disk_entries() -> Vec<Value> {
    let disks = Disks::new_with_refreshed_list();
    let mut rows = Vec::new();

    for disk in disks.list() {
        let total_bytes = disk.total_space();
        if total_bytes == 0 {
            continue;
        }

        let available_bytes = disk.available_space().min(total_bytes);
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        let mount = display_path(disk.mount_point());
        let name = disk.name().to_string_lossy().into_owned();
        let display_name = if name.is_empty() { mount.clone() } else { name };
        let file_system = disk.file_system().to_string_lossy().into_owned();

        let total_gb = round1(total_bytes as f64 / GIB);
        let available_gb = round1(available_bytes as f64 / GIB);
        let used_gb = round1((total_gb - available_gb).max(0.0));
        let used_pct = if total_gb > 0.0 {
            round1((used_gb / total_gb * 100.0).clamp(0.0, 100.0))
        } else {
            0.0
        };

        rows.push(json!({
            "mount": mount,
            "name": display_name,
            "file_system": file_system,
            "kind": format!("{:?}", disk.kind()),
            "removable": disk.is_removable(),
            "total_bytes": total_bytes,
            "used_bytes": used_bytes,
            "available_bytes": available_bytes,
            "total_gb": total_gb,
            "free_gb": available_gb,
            "used_gb": used_gb,
            "used_pct": used_pct,
        }));
    }

    rows
}

fn collect_cameras(termux: bool) -> Value {
    if !termux {
        return unavailable(
            "camera enumeration is only available through Termux:API on Android",
            std::env::consts::OS,
        );
    }

    let result = termux_api::run_termux_json("termux-camera-info", &[], 6_000);
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        let reason = failure_reason(&result, "termux-camera-info did not answer");
        let fix = failure_fix(&result).unwrap_or_else(|| termux_api::TERMUX_API_FIX.to_string());
        return unavailable_with_fix(&reason, "termux-camera-info", &fix);
    }

    let data = result.get("data").cloned().unwrap_or(Value::Null);
    if data.is_null() && result.get("parsed").and_then(Value::as_bool) == Some(false) {
        return unavailable(
            "termux-camera-info did not return JSON",
            "termux-camera-info",
        );
    }

    let items: Vec<&Value> = match &data {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![&data],
        _ => Vec::new(),
    };
    let cameras: Vec<Value> = items
        .iter()
        .copied()
        .filter_map(normalize_camera_item)
        .collect();
    let count = cameras.len();

    json!({
        "available": true,
        "source": "termux-camera-info",
        "count": count,
        "cameras": cameras,
    })
}

fn normalize_camera_item(item: &Value) -> Option<Value> {
    let object = item.as_object()?;

    let id = object
        .get("id")
        .cloned()
        .or_else(|| object.get("camera_id").cloned())
        .unwrap_or(Value::Null);
    let facing = object
        .get("facing")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let max_resolution = object
        .get("max_resolution")
        .cloned()
        .or_else(|| max_resolution_from_sizes(object.get("jpeg_output_sizes")))
        .unwrap_or(Value::Null);
    let focal_lengths = object
        .get("focal_lengths")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let modes = object
        .get("modes")
        .cloned()
        .or_else(|| object.get("supported_modes").cloned())
        .unwrap_or_else(|| json!([]));

    Some(json!({
        "id": id,
        "facing": facing,
        "max_resolution": max_resolution,
        "focal_lengths": focal_lengths,
        "modes": modes,
    }))
}

fn max_resolution_from_sizes(sizes: Option<&Value>) -> Option<Value> {
    let first = sizes?.as_array()?.first()?;

    if let Some(object) = first.as_object() {
        let width = json_i64(object.get("width"))?;
        let height = json_i64(object.get("height"))?;
        return Some(json!(format!("{width}x{height}")));
    }

    first.as_str().map(|size| json!(size))
}

fn collect_microphones(termux: bool) -> Value {
    if termux {
        return unavailable_with_fix(
            "Android does not expose capture-device enumeration to apps",
            "android",
            MICROPHONE_FIX,
        );
    }

    unavailable(
        "capture-device enumeration is not available on this platform",
        std::env::consts::OS,
    )
}

fn collect_sensors(termux: bool, sensor: Option<&str>) -> Value {
    if termux {
        return termux_sensors(sensor);
    }

    if cfg!(target_os = "linux") || cfg!(target_os = "android") {
        let thermal = read_thermal_zones();
        if !thermal.is_empty() {
            let count = thermal.len();
            return json!({
                "available": true,
                "source": "/sys/class/thermal",
                "sampling": "values",
                "count": count,
                "thermal": thermal,
            });
        }
    }

    #[cfg(target_os = "macos")]
    if let Some((source, thermal)) = read_macos_thermal() {
        return json!({
            "available": true,
            "source": source,
            "sampling": "state",
            "thermal": thermal,
        });
    }

    unavailable(
        "no sensor source is available on this platform",
        std::env::consts::OS,
    )
}

fn termux_sensors(sensor: Option<&str>) -> Value {
    let listing = termux_api::run_termux_json("termux-sensor", &["-l"], 6_000);
    let mut names: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;

    if listing.get("ok").and_then(Value::as_bool) == Some(true) {
        let data = listing.get("data").cloned().unwrap_or(Value::Null);
        names = parse_sensor_names(&data);
        if names.is_empty() {
            reason = Some("termux-sensor listed no sensors".to_string());
        }
    } else {
        reason = Some(failure_reason(&listing, "termux-sensor did not answer"));
    }

    let sample = match sensor {
        Some(name) => {
            let result =
                termux_api::run_termux_json("termux-sensor", &["-s", name, "-n", "1"], 8_000);
            if result.get("ok").and_then(Value::as_bool) == Some(true) {
                Some(result.get("data").cloned().unwrap_or(Value::Null))
            } else {
                reason.get_or_insert_with(|| {
                    failure_reason(&result, "termux-sensor did not return a sample")
                });
                None
            }
        }
        None => None,
    };

    if names.is_empty() && sample.is_none() {
        let reason = reason.unwrap_or_else(|| "termux-sensor returned no sensors".to_string());
        let maybe_fix = failure_fix(&listing);
        if let Some(fix) = maybe_fix {
            return unavailable_with_fix(&reason, "termux-sensor", &fix);
        }
        return unavailable(&reason, "termux-sensor");
    }

    let count = names.len();
    let sampling = if sample.is_some() { "values" } else { "names" };

    json!({
        "available": true,
        "source": "termux-sensor",
        "sampling": sampling,
        "count": count,
        "sensors": names,
        "sample": sample.unwrap_or(Value::Null),
    })
}

/// Parse `termux-sensor -l` output: `{"sensors": [...]}` or a bare array.
fn parse_sensor_names(value: &Value) -> Vec<String> {
    let mut names = Vec::new();

    match value {
        Value::Array(items) => {
            for item in items {
                collect_sensor_name(item, &mut names);
            }
        }
        Value::Object(object) => {
            if let Some(list) = object.get("sensors") {
                if let Some(items) = list.as_array() {
                    for item in items {
                        collect_sensor_name(item, &mut names);
                    }
                } else if let Some(name) = list.as_str() {
                    push_sensor_name(name, &mut names);
                }
            } else if let Some(name) = object.get("name").and_then(Value::as_str) {
                push_sensor_name(name, &mut names);
            } else if let Some(name) = object.get("sensor").and_then(Value::as_str) {
                push_sensor_name(name, &mut names);
            }
        }
        _ => {}
    }

    names
}

fn collect_sensor_name(value: &Value, names: &mut Vec<String>) {
    if let Some(name) = value.as_str() {
        push_sensor_name(name, names);
        return;
    }
    if let Some(object) = value.as_object() {
        if let Some(name) = object.get("name").and_then(Value::as_str) {
            push_sensor_name(name, names);
        } else if let Some(name) = object.get("sensor").and_then(Value::as_str) {
            push_sensor_name(name, names);
        }
    }
}

fn push_sensor_name(name: &str, names: &mut Vec<String>) {
    let name = name.trim();
    if !name.is_empty() && !names.iter().any(|existing| existing.as_str() == name) {
        names.push(name.to_string());
    }
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

fn termux_capabilities() -> Value {
    let mut commands = Map::new();
    let mut missing: Vec<&str> = Vec::new();

    for &command in termux_api::REQUIRED_COMMANDS {
        let exists = termux_api::command_exists(command);
        commands.insert(command.to_string(), json!(exists));
        if !exists {
            missing.push(command);
        }
    }

    let installed = termux_api::MANDATORY_COMMANDS
        .iter()
        .all(|command| termux_api::command_exists(command));
    let shared_path = shared_storage_path();
    let storage_permission = shared_path.is_dir();

    let mut block = json!({
        "available": true,
        "source": "termux-api + getprop",
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "device_class": android_device_class(),
        "termux_env": true,
        "installed": installed,
        "commands": Value::Object(commands),
        "missing": missing,
        "storage_permission": storage_permission,
        "shared_path": display_path(&shared_path),
        "sections": DEVICE_SECTIONS,
    });

    if !installed {
        block["fix"] = json!(termux_api::TERMUX_API_FIX);
    }
    if !storage_permission {
        block["storage_fix"] = json!(termux_api::TERMUX_STORAGE_FIX);
    }

    block
}

fn desktop_capabilities() -> Value {
    json!({
        "available": true,
        "source": "sysinfo + std::env::consts",
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpu_arch": System::cpu_arch(),
        "device_class": desktop_device_class(),
        "termux_env": false,
        "termux_api": {
            "installed": false,
            "commands": {},
            "missing": [],
            "reason": "Termux:API is only available on Android/Termux",
        },
        "sections": DEVICE_SECTIONS,
    })
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn getprop(name: &str) -> String {
    for program in ["getprop", "/system/bin/getprop"] {
        let Ok(output) = Command::new(program).arg(name).output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !value.is_empty() {
            return value;
        }
    }
    String::new()
}

fn read_file(path: &str) -> String {
    read_text(Path::new(path))
}

fn read_text(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

fn read_int_file(path: &Path) -> Option<i64> {
    read_text(path).split_whitespace().next()?.parse().ok()
}

fn termux_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/data/data/com.termux/files/home"))
}

fn shared_storage_path() -> PathBuf {
    termux_home().join("storage").join("shared")
}

fn first_env(keys: &[&str]) -> String {
    for key in keys {
        if let Ok(value) = std::env::var(*key) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    String::new()
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn block_str<'a>(block: &'a Value, key: &str) -> &'a str {
    block.get(key).and_then(Value::as_str).unwrap_or("")
}

fn json_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number as i64))
    })
}

fn json_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_i64().map(|number| number as f64))
    })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

fn percent(used: f64, total: f64) -> f64 {
    if total > 0.0 {
        round1((used / total * 100.0).clamp(0.0, 100.0))
    } else {
        0.0
    }
}

fn unavailable(reason: &str, source: &str) -> Value {
    json!({
        "available": false,
        "reason": reason,
        "source": source,
    })
}

fn unavailable_with_fix(reason: &str, source: &str, fix: &str) -> Value {
    let mut block = unavailable(reason, source);
    if !fix.is_empty() {
        block["fix"] = json!(fix);
    }
    block
}

fn failure_reason(value: &Value, fallback: &str) -> String {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("reason").and_then(Value::as_str))
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn failure_fix(value: &Value) -> Option<String> {
    value
        .get("fix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|fix| !fix.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "rhm-device-info-{tag}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp directory");
        path
    }

    #[test]
    fn tool_definition_exposes_every_section_and_option() {
        let definitions = device_info_tool_definitions();
        assert_eq!(definitions.len(), 1);

        let definition = &definitions[0];
        assert_eq!(definition.name, "device_info");
        assert!(!definition.description.is_empty());

        let properties = &definition.input_schema["properties"];
        let enum_values = properties["section"]["enum"]
            .as_array()
            .expect("section enum");
        assert_eq!(enum_values.len(), 13);
        for &section in DEVICE_INFO_SECTIONS {
            assert!(
                enum_values
                    .iter()
                    .any(|value| value.as_str() == Some(section)),
                "missing section {section}"
            );
        }
        assert_eq!(properties["fresh"]["type"].as_str(), Some("boolean"));
        assert_eq!(properties["no_cache"]["type"].as_str(), Some("boolean"));
        assert_eq!(properties["quick"]["type"].as_str(), Some("boolean"));
        assert_eq!(properties["sensor"]["type"].as_str(), Some("string"));
    }

    #[test]
    fn every_valid_section_returns_an_object() {
        let policy = NodePolicy::default();

        for &section in DEVICE_INFO_SECTIONS {
            let value = device_info(&policy, &json!({ "section": section, "quick": true }))
                .unwrap_or_else(|error| panic!("section {section} failed: {error}"));
            assert!(value.is_object(), "section {section} returned a non-object");
        }
    }

    #[test]
    fn invalid_section_is_an_error_and_quick_is_accepted() {
        let policy = NodePolicy::default();

        let error = device_info(&policy, &json!({ "section": "firmware" })).unwrap_err();
        assert!(error.contains("unknown section"));

        let value = device_info(
            &policy,
            &json!({ "section": "summary", "quick": true, "fresh": true }),
        )
        .expect("summary with quick/fresh");
        assert_eq!(value.get("available").and_then(Value::as_bool), Some(true));
        assert!(value.get("lines").and_then(Value::as_array).is_some());

        let all =
            device_info(&policy, &json!({ "section": "all", "quick": true })).expect("all quick");
        let object = all.as_object().expect("all object");
        assert!(object.contains_key("_meta"));
        assert!(object.contains_key("device"));
        // Slow sections are omitted in quick mode.
        assert!(!object.contains_key("network"));
        assert!(!object.contains_key("cameras"));
        assert!(!object.contains_key("microphones"));
        assert!(!object.contains_key("sensors"));
    }

    #[test]
    fn invalid_sensor_names_are_rejected_before_running_termux_sensor() {
        let policy = NodePolicy::default();

        for sensor in ["-a", "accel;rm", "../foo", ""] {
            let error = device_info(&policy, &json!({ "section": "sensors", "sensor": sensor }))
                .expect_err("unsafe sensor name should be rejected");
            assert!(
                error.to_ascii_lowercase().contains("sensor"),
                "unexpected error for {sensor:?}: {error}"
            );
        }
    }

    #[test]
    fn cpu_model_skips_numeric_processor_entries() {
        assert_eq!(
            parse_cpu_model("processor\t: 0\nmodel name\t: Example CPU\n").as_deref(),
            Some("Example CPU")
        );
        assert_eq!(
            parse_cpu_model("processor\t: 0\nHardware\t: Qualcomm SoC\n").as_deref(),
            Some("Qualcomm SoC")
        );
        assert_eq!(parse_cpu_model("processor\t: 0\n").as_deref(), None);
    }

    #[test]
    fn meminfo_parses_kernel_values() {
        let info = parse_meminfo(
            "MemTotal:        8000000 kB\n\
             MemFree:         1000000 kB\n\
             MemAvailable:    4000000 kB\n\
             Buffers:          100000 kB\n\
             Cached:          2000000 kB\n\
             SwapTotal:       2000000 kB\n\
             SwapFree:        1500000 kB\n",
        );

        assert_eq!(info.total_kb, 8_000_000);
        assert_eq!(info.free_kb, 1_000_000);
        assert_eq!(info.available_kb, 4_000_000);
        assert_eq!(info.buffers_kb, 100_000);
        assert_eq!(info.cached_kb, 2_000_000);
        assert_eq!(info.swap_total_kb, 2_000_000);
        assert_eq!(info.swap_free_kb, 1_500_000);

        let block = meminfo_json(&info);
        assert_eq!(block["used_mb"].as_f64(), Some(3_906.3)); // (8000000-4000000)/1024
    }

    #[test]
    fn proc_net_dev_counts_rx_and_tx() {
        let rows = parse_proc_net_dev(
            "Inter-|   Receive                                                |  Transmit\n\
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets\n\
             wlan0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0\n\
             rmnet0: 3000 30 0 0 0 0 0 0 4000 40 0 0 0 0 0 0\n",
        );

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"].as_str(), Some("wlan0"));
        assert_eq!(rows[0]["rx_bytes"].as_u64(), Some(1000));
        assert_eq!(rows[0]["tx_bytes"].as_u64(), Some(2000));
        assert_eq!(rows[1]["name"].as_str(), Some("rmnet0"));
        assert_eq!(rows[1]["rx_bytes"].as_u64(), Some(3000));
        assert_eq!(rows[1]["tx_bytes"].as_u64(), Some(4000));
    }

    #[test]
    fn sysfs_battery_directory_is_converted_to_si_units() {
        let directory = temp_test_dir("battery");
        fs::write(directory.join("capacity"), "87\n").unwrap();
        fs::write(directory.join("status"), "Charging\n").unwrap();
        fs::write(directory.join("temp"), "310\n").unwrap();
        fs::write(directory.join("voltage_now"), "4200000\n").unwrap();
        fs::write(directory.join("current_now"), "1500000\n").unwrap();

        let block = parse_sysfs_battery_dir(&directory).expect("battery block");
        assert_eq!(block["percent"].as_i64(), Some(87));
        assert_eq!(block["status"].as_str(), Some("charging"));
        assert_eq!(block["charging"].as_bool(), Some(true));
        assert_eq!(block["temperature_c"].as_f64(), Some(31.0));
        assert_eq!(block["voltage_v"].as_f64(), Some(4.2));
        assert_eq!(block["current_a"].as_f64(), Some(1.5));

        let empty = temp_test_dir("battery-empty");
        assert!(parse_sysfs_battery_dir(&empty).is_none());

        let _ = fs::remove_dir_all(&directory);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn thermal_readings_are_plausible_temperatures() {
        assert_eq!(parse_thermal_millidegrees("cpu-0", 38_300), Some(38.3));
        assert_eq!(parse_thermal_millidegrees("cpu-0", 38), Some(38.0));
        assert_eq!(parse_thermal_millidegrees("cpu-0", -273_000), None);
        assert_eq!(parse_thermal_millidegrees("cpu-0", 200_000), None);
        assert_eq!(parse_thermal_millidegrees("lvl", 750), None);
        assert_eq!(parse_thermal_millidegrees("bcl", 900), None);
    }

    #[test]
    fn negative_thermal_millidegrees_are_scaled_without_overflow() {
        assert_eq!(parse_thermal_millidegrees("cpu-0", -5_000), Some(-5.0));
        assert_eq!(parse_thermal_millidegrees("cpu-0", -38_300), Some(-38.3));
        assert_eq!(parse_thermal_millidegrees("cpu-0", i64::MIN), None);
    }

    #[test]
    fn load_average_is_not_fabricated_on_windows() {
        let load = load_json();

        if cfg!(windows) {
            assert_eq!(
                load,
                json!({
                    "available": false,
                    "reason": "load average is not available on Windows",
                })
            );
        } else {
            assert!(load.get("1m").and_then(Value::as_f64).is_some());
            assert!(load.get("5m").and_then(Value::as_f64).is_some());
            assert!(load.get("15m").and_then(Value::as_f64).is_some());
        }
    }

    #[test]
    fn locale_tags_are_split_into_language_and_region() {
        assert_eq!(
            parse_locale_tag("en-US"),
            Some(("en".to_string(), "US".to_string()))
        );
        assert_eq!(
            parse_locale_tag("en_US.UTF-8"),
            Some(("en".to_string(), "US".to_string()))
        );
        assert_eq!(
            parse_locale_tag("zh-Hans-CN"),
            Some(("zh".to_string(), "CN".to_string()))
        );
        assert_eq!(
            parse_locale_tag("fr"),
            Some(("fr".to_string(), String::new()))
        );
        assert_eq!(
            parse_locale_tag("en-US,en;q=0.9"),
            Some(("en".to_string(), "US".to_string()))
        );
        assert_eq!(parse_locale_tag("C"), None);
        assert_eq!(parse_locale_tag(""), None);
    }

    #[test]
    fn camera_items_are_normalized() {
        let camera = normalize_camera_item(&json!({
            "id": 0,
            "facing": "BACK",
            "jpeg_output_sizes": [{ "width": 4000, "height": 3000 }],
            "focal_lengths": [4.5, 6.0],
            "modes": ["photo", "video"]
        }))
        .expect("camera");

        assert_eq!(camera["id"].as_i64(), Some(0));
        assert_eq!(camera["facing"].as_str(), Some("back"));
        assert_eq!(camera["max_resolution"].as_str(), Some("4000x3000"));
        assert_eq!(
            camera["focal_lengths"].as_array().map(|items| items.len()),
            Some(2)
        );
        assert_eq!(camera["modes"].as_array().map(|items| items.len()), Some(2));

        assert!(normalize_camera_item(&json!("not a camera")).is_none());
    }

    #[test]
    fn sensor_names_are_deduplicated() {
        assert_eq!(
            parse_sensor_names(&json!({ "sensors": ["ACCELEROMETER", "GYROSCOPE"] })),
            vec!["ACCELEROMETER".to_string(), "GYROSCOPE".to_string()]
        );
        assert_eq!(
            parse_sensor_names(&json!(["A", { "name": "B" }, "A", { "sensor": "C" }])),
            vec!["A".to_string(), "B".to_string(), "C".to_string()]
        );
        assert!(parse_sensor_names(&json!(null)).is_empty());
    }

    #[test]
    fn cellinfo_uses_the_best_registered_cell() {
        let signal = parse_cellinfo_signal(&json!([
            { "registered": false, "dbm": -70, "level": 4 },
            { "registered": true, "dbm": -97, "level": 2 },
            { "registered": true, "dbm": -105 }
        ]));
        assert_eq!(signal, Some((-97, 2)));

        let derived = parse_cellinfo_signal(&json!({ "dbm": -105 }));
        assert_eq!(derived, Some((-105, 2)));

        let rsrp = parse_cellinfo_signal(&json!([{ "rsrp": -85 }]));
        assert_eq!(rsrp, Some((-85, 4)));

        assert_eq!(parse_cellinfo_signal(&json!([])), None);
        assert_eq!(parse_cellinfo_signal(&json!({ "dbm": 12 })), None);
    }

    #[test]
    fn utc_timestamps_are_formatted_without_chrono() {
        assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_iso8601(1), "1970-01-01T00:00:01Z");
        assert_eq!(format_utc_iso8601(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc_iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn utc_offset_is_only_emitted_for_utc_timezones() {
        for zone in [
            "UTC",
            "utc",
            "Etc/UTC",
            "etc/utc",
            "GMT",
            "Etc/GMT",
            "Z",
            "UTC+0",
            "utc+00:00",
            " UTC ",
        ] {
            assert_eq!(utc_offset_value(zone), json!("+0000"), "zone {zone:?}");
        }

        for zone in [
            "",
            "Asia/Kolkata",
            "America/New_York",
            "Europe/London",
            "GMT+1",
            "UTC+05:30",
            "Etc/GMT+5",
            "unknown",
        ] {
            assert_eq!(utc_offset_value(zone), Value::Null, "zone {zone:?}");
        }
    }

    #[test]
    fn windows_battery_status_mapping_covers_charging_discharging_full_and_absent() {
        let charging = windows_battery_from_status(1, 8, 72);
        assert_eq!(charging["available"], true);
        assert_eq!(charging["percent"], 72);
        assert_eq!(charging["is_charging"], true);
        assert_eq!(charging["status"], "charging");

        let full = windows_battery_from_status(1, 1, 100);
        assert_eq!(full["available"], true);
        assert_eq!(full["percent"], 100);
        assert_eq!(full["is_charging"], true);
        assert_eq!(full["status"], "full");

        let discharging = windows_battery_from_status(0, 1, 64);
        assert_eq!(discharging["available"], true);
        assert_eq!(discharging["percent"], 64);
        assert_eq!(discharging["is_charging"], false);
        assert_eq!(discharging["status"], "discharging");

        let unknown = windows_battery_from_status(255, 0, 255);
        assert_eq!(unknown["available"], true);
        assert!(unknown["percent"].is_null());
        assert_eq!(unknown["is_charging"], false);
        assert_eq!(unknown["status"], "unknown");

        let no_battery = windows_battery_from_status(1, 128, 255);
        assert_eq!(no_battery["available"], false);
    }

    #[test]
    fn pmset_batt_parses_charging_discharging_charged_and_desktop_absent() {
        let charging = parse_pmset_batt(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=1234567)\t87%; charging; 0:42 remaining present: true\n",
        );
        assert_eq!(charging["available"], true);
        assert_eq!(charging["source"], "pmset");
        assert_eq!(charging["name"], "InternalBattery-0");
        assert_eq!(charging["percent"], 87);
        assert_eq!(charging["status"], "charging");
        assert_eq!(charging["charging"], true);
        assert_eq!(charging["power_source"], "AC Power");

        let discharging = parse_pmset_batt(
            "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=1234567)\t62%; discharging; 4:12 remaining present: true\n",
        );
        assert_eq!(discharging["available"], true);
        assert_eq!(discharging["percent"], 62);
        assert_eq!(discharging["status"], "discharging");
        assert_eq!(discharging["charging"], false);
        assert_eq!(discharging["power_source"], "Battery Power");

        let charged = parse_pmset_batt(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=1234567)\t100%; charged; 0:00 remaining present: true\n",
        );
        assert_eq!(charged["available"], true);
        assert_eq!(charged["percent"], 100);
        assert_eq!(charged["status"], "charged");
        assert_eq!(charged["charging"], false);
        assert_eq!(charged["power_source"], "AC Power");

        let finishing = parse_pmset_batt(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=1234567)\t99%; finishing charge; 0:05 remaining present: true\n",
        );
        assert_eq!(finishing["available"], true);
        assert_eq!(finishing["percent"], 99);
        assert_eq!(finishing["status"], "finishing charge");
        assert_eq!(finishing["charging"], true);
        assert_eq!(finishing["power_source"], "AC Power");

        let desktop = parse_pmset_batt("Now drawing from 'AC Power'\n");
        assert_eq!(desktop["available"], false);
        assert_eq!(desktop["reason"], "no internal battery detected");
        assert_eq!(desktop["source"], "pmset");
        assert_eq!(desktop["power_source"], "AC Power");
    }

    #[test]
    fn pmset_therm_parses_normal_throttled_and_error_outputs() {
        let normal = parse_pmset_therm(
            "Note: No thermal warning level has been recorded\n\
             Note: No performance warning level has been recorded\n\
             CPU_Scheduler_Limit \t= 100\n\
             CPU_Available_CPUs \t= 8\n\
             CPU_Speed_Limit \t= 100\n",
        )
        .expect("normal thermal state");
        assert_eq!(normal["state"], "normal");
        assert_eq!(normal["cpu_speed_limit"], 100);
        assert_eq!(normal["scheduler_limit"], 100);
        assert_eq!(normal["available_cpus"], 8);
        assert_eq!(normal["thermal_warning"], false);
        assert_eq!(normal["performance_warning"], false);

        let throttled = parse_pmset_therm(
            "CPU_Speed_Limit = 65\n\
             Scheduler_Limit = 80\n\
             Thermal_Level = 2\n",
        )
        .expect("throttled thermal state");
        assert_eq!(throttled["state"], "throttled");
        assert_eq!(throttled["cpu_speed_limit"], 65);
        assert_eq!(throttled["scheduler_limit"], 80);
        assert_eq!(throttled["thermal_level"], 2);

        let note_only = parse_pmset_therm(
            "Note: No thermal warning level has been recorded\n\
             Note: No performance warning level has been recorded\n",
        )
        .expect("note-only thermal state");
        assert_eq!(note_only["state"], "normal");
        assert_eq!(note_only["thermal_warning"], false);

        assert!(parse_pmset_therm(
            "Error:Failed to get thermal warning level with error code 0xe00002bc\n\
             Error: Failed to get performance warning level with error code 0xe00002bc\n\
             Error: No CPU power status with error code 0xe00002bc\n",
        )
        .is_none());
        assert!(parse_pmset_therm("").is_none());
    }

    // -----------------------------------------------------------------------
    // Snapshot cache
    // -----------------------------------------------------------------------

    static DEVICE_INFO_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Serializes cache tests and clears the process-wide cache on entry and
    /// exit so no test can observe another test's snapshot.
    struct DeviceInfoCacheTestGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl DeviceInfoCacheTestGuard {
        fn new() -> Self {
            let _lock = DEVICE_INFO_CACHE_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            clear_device_info_cache();
            Self { _lock }
        }
    }

    impl Drop for DeviceInfoCacheTestGuard {
        fn drop(&mut self) {
            clear_device_info_cache();
        }
    }

    fn cache_test_key() -> DeviceInfoCacheKey {
        device_info_cache_key("battery", false, None, termux_api::is_termux_env())
    }

    #[test]
    fn cache_hit_within_ttl_and_refresh_aliases_bypass_it() {
        let _guard = DeviceInfoCacheTestGuard::new();
        let policy = NodePolicy::default();
        let key = cache_test_key();
        device_info_cache_guard().insert(
            key.clone(),
            json!({ "cache_test_marker": true }),
            Instant::now(),
        );

        let hit = device_info(&policy, &json!({ "section": "battery" })).expect("cached battery");
        assert_eq!(hit["cache_test_marker"], json!(true));

        for args in [
            json!({ "section": "battery", "refresh": true }),
            json!({ "section": "battery", "fresh": true }),
            json!({ "section": "battery", "no_cache": true }),
        ] {
            // Re-seed before every case: `refresh` and `fresh` replace the
            // cached snapshot, so a single seed would make later cases vacuous.
            device_info_cache_guard().insert(
                key.clone(),
                json!({ "cache_test_marker": true }),
                Instant::now(),
            );

            let fresh = device_info(&policy, &args).expect("fresh battery");
            assert!(
                fresh.get("cache_test_marker").is_none(),
                "cache bypass failed for {args}"
            );
            assert!(fresh.is_object());

            if bool_arg(&args, "no_cache") {
                // `no_cache` bypasses reads but must not overwrite the seed.
                let cached = device_info_cache_guard()
                    .get(&key, Instant::now())
                    .expect("seeded snapshot should still be cached");
                assert_eq!(cached["cache_test_marker"], json!(true));
            }
        }
    }

    #[test]
    fn expired_cache_entries_are_ignored() {
        let _guard = DeviceInfoCacheTestGuard::new();
        let key = cache_test_key();
        let stored_at = Instant::now();
        device_info_cache_guard().insert(
            key.clone(),
            json!({ "cache_test_marker": true }),
            stored_at,
        );

        // Probe with a synthetic post-TTL instant instead of subtracting from
        // `Instant::now()`, which can panic on hosts with very low uptime.
        let after_ttl = stored_at + DEVICE_INFO_CACHE_TTL + Duration::from_secs(1);
        assert!(
            device_info_cache_guard().get(&key, after_ttl).is_none(),
            "expired snapshot must not be served"
        );
    }

    #[test]
    fn cache_is_keyed_by_request_options_and_clears_cleanly() {
        let _guard = DeviceInfoCacheTestGuard::new();
        let policy = NodePolicy::default();
        let battery_key = cache_test_key();
        device_info_cache_guard().insert(
            battery_key.clone(),
            json!({ "cache_test_marker": true }),
            Instant::now(),
        );

        // A different section and a different `quick` flag must both miss.
        for args in [
            json!({ "section": "summary", "quick": true }),
            json!({ "section": "battery", "quick": true }),
        ] {
            let value = device_info(&policy, &args).expect("uncached section");
            assert!(
                value.get("cache_test_marker").is_none(),
                "unexpected cache hit for {args}"
            );
        }

        assert!(device_info_cache_guard()
            .get(&battery_key, Instant::now())
            .is_some());
        clear_device_info_cache();
        assert!(device_info_cache_guard()
            .get(&battery_key, Instant::now())
            .is_none());
    }
}
