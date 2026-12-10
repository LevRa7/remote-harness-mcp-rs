//! Read-only user-context snapshot (`win_places`).
//!
//! Answers "where are the user's folders, recent files, and drives?" in one
//! fast call without scanning disks. Behaviour mirrors the v0.7.6 Python
//! reference (`core/platforms/windows/places.py`):
//!
//! * known folders from `USERPROFILE` on Windows and XDG user dirs elsewhere;
//! * Windows recent files from `%APPDATA%\Microsoft\Windows\Recent`, reading
//!   `.lnk` targets with a small dependency-free MS-SHLLINK parser;
//! * drives/mounts via [`sysinfo::Disks`] (empty removable drives omitted),
//!   including WSL2 `/mnt/[a-z]` mounts on Linux;
//! * top-level directories per drive, skipping hidden Windows `$*` system
//!   directories.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sysinfo::Disks;

use crate::protocol::ToolDefinition;

/// Default number of recent files returned by `win_places`.
pub const DEFAULT_RECENT_LIMIT: usize = 20;
/// Hard cap for `recent_limit`.
pub const MAX_RECENT_LIMIT: usize = 100;
/// Default number of top-level directories listed per drive.
pub const DEFAULT_TOP_LEVEL_LIMIT: usize = 30;
/// Hard cap for `top_level_limit`.
pub const MAX_TOP_LEVEL_LIMIT: usize = 100;

/// Standard subdirectory names used to resolve known folders. The reference
/// resolves these through `SHGetKnownFolderPath`; without the `windows` crate
/// we use the same fallback the reference already applies under `USERPROFILE`.
const KNOWN_FOLDER_FALLBACKS: &[(&str, &str)] = &[
    ("desktop", "Desktop"),
    ("documents", "Documents"),
    ("downloads", "Downloads"),
    ("pictures", "Pictures"),
    ("videos", "Videos"),
    ("music", "Music"),
];

/// XDG user-dir keys and the environment variables that can override them.
const XDG_DIR_VARS: &[(&str, &str)] = &[
    ("desktop", "XDG_DESKTOP_DIR"),
    ("documents", "XDG_DOCUMENTS_DIR"),
    ("downloads", "XDG_DOWNLOAD_DIR"),
    ("pictures", "XDG_PICTURES_DIR"),
    ("videos", "XDG_VIDEOS_DIR"),
    ("music", "XDG_MUSIC_DIR"),
];

/// Non-`$` top-level Windows directories that are still noise.
const SKIP_TOP_LEVEL: &[&str] = &[
    "system volume information",
    "config.msi",
    "recovery",
    "perflogs",
    "msocache",
];

/// Primary external storage root on Android devices.
const ANDROID_STORAGE_ROOT: &str = "/storage/emulated/0";

/// Standard user-visible directories under `/storage/emulated/0` on Android.
const ANDROID_KNOWN_FOLDERS: &[(&str, &str)] = &[
    ("downloads", "Download"),
    ("dcim", "DCIM"),
    ("pictures", "Pictures"),
    ("documents", "Documents"),
    ("music", "Music"),
    ("movies", "Movies"),
];

/// System mount prefixes filtered out of `win_places` drives on Android.
const ANDROID_SKIP_MOUNT_PREFIXES: &[&str] = &[
    "/apex", "/system", "/vendor", "/product", "/odm", "/dev", "/proc", "/sys",
];

/// System mount prefixes filtered out of `win_places` drives on Linux/WSL2
/// (e.g. WSL2 kernel module squashfs and snap loop mounts).
const LINUX_SKIP_MOUNT_PREFIXES: &[&str] = &["/lib/modules", "/usr/lib/modules", "/snap"];

/// System mount prefixes filtered out of `win_places` drives on macOS.
const MACOS_SKIP_MOUNT_PREFIXES: &[&str] = &[
    "/System/Volumes/VM",
    "/System/Volumes/Preboot",
    "/System/Volumes/Update",
    "/System/Volumes/xarts",
    "/System/Volumes/iSCPreboot",
    "/System/Volumes/Hardware",
    "/System/Volumes/Recovery",
    "/System/Volumes/FieldService",
    "/System/Volumes/BaseSystem",
    "/dev",
];

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// How long a `win_places` snapshot stays reusable. The tool walks recent
/// shortcuts and enumerates every drive plus its top-level directories, so
/// dashboard-style polling reuses the enumeration for a few seconds without
/// letting the folder list drift far from the live host.
const WIN_PLACES_CACHE_TTL: Duration = Duration::from_secs(15);
/// Upper bound on cached snapshots, one per sandbox root/parameter
/// combination. Sandbox roots change rarely, so a handful is plenty.
const WIN_PLACES_CACHE_MAX_ENTRIES: usize = 16;

// MS-SHLLINK constants.
const LNK_HEADER_SIZE: usize = 0x4C;
const LNK_MAX_BYTES: u64 = 64 * 1024;
const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
const FLAG_HAS_LINK_TARGET_ID_LIST: u32 = 0x01;
const FLAG_HAS_LINK_INFO: u32 = 0x02;

/// MCP tool definition for `win_places`.
pub fn win_places_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "win_places",
        description: "Read-only snapshot of user folders, recent files, and drives.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "only_existing_recent": {
                    "type": "boolean",
                    "description": "Only return recent files that still exist (default true)."
                },
                "recent_limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_RECENT_LIMIT,
                    "description": "Maximum recent files to return (default 20)."
                },
                "top_level_limit": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_TOP_LEVEL_LIMIT,
                    "description": "Maximum top-level directories per drive (default 30)."
                },
                "refresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Force a fresh enumeration, bypassing the short-lived \
        snapshot cache. `fresh` is an alias; `no_cache` bypasses the cache without updating it."
                },
                "fresh": {
                    "type": "boolean",
                    "default": false,
                    "description": "Bypass the short-lived snapshot cache (alias for `refresh`)."
                },
                "no_cache": {
                    "type": "boolean",
                    "default": false,
                    "description": "Bypass the short-lived cache without overwriting the cached snapshot."
                }
            },
            "additionalProperties": false
        }),
    }]
}

/// `win_places` MCP tool implementation.
pub fn win_places(args: &Value) -> Result<Value, String> {
    let sandbox_root = crate::node_tools::active_sandbox_root();
    win_places_with_sandbox(args, sandbox_root.as_deref())
}

/// Implementation with an explicit sandbox root so the cache key is derived
/// from the sandbox that is actually in force for this call, and so tests can
/// exercise sandbox changes deterministically.
fn win_places_with_sandbox(args: &Value, sandbox_root: Option<&Path>) -> Result<Value, String> {
    if !args.is_object() && !args.is_null() {
        return Err("arguments must be a JSON object".to_string());
    }

    let only_existing_recent = bool_arg(args, "only_existing_recent", true)?;
    let recent_limit = limited_usize_arg(
        args,
        "recent_limit",
        DEFAULT_RECENT_LIMIT,
        1,
        MAX_RECENT_LIMIT,
    )?;
    let top_level_limit = limited_usize_arg(
        args,
        "top_level_limit",
        DEFAULT_TOP_LEVEL_LIMIT,
        0,
        MAX_TOP_LEVEL_LIMIT,
    )?;
    // `refresh` re-reads and replaces the cached snapshot; `no_cache` neither
    // reads nor stores one.
    let refresh = bool_arg(args, "refresh", false)? || bool_arg(args, "fresh", false)?;
    let no_cache = bool_arg(args, "no_cache", false)?;

    let cache_key = win_places_cache_key(
        sandbox_root,
        only_existing_recent,
        recent_limit,
        top_level_limit,
    );

    if !refresh && !no_cache {
        if let Some(mut cached) = win_places_cache_guard().get(&cache_key, Instant::now()) {
            // SEC-05 and the sandbox guard are re-run on every cache hit. The
            // key already includes the sandbox root, but re-filtering makes the
            // guarantee explicit: no cached recent target can escape the
            // sandbox or point at credential material, even if the sandbox or
            // the sensitive-path rules changed since the snapshot was stored.
            enforce_cached_recent_guards(&mut cached, sandbox_root);
            return Ok(cached);
        }
    }

    let started = Instant::now();
    let known_folders_json = known_folders_json();
    let recent = recent_files_with_sandbox(recent_limit, only_existing_recent, sandbox_root);
    let recent_count = recent.len();
    let drives = drives_overview(top_level_limit);
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let value = json!({
        "platform": std::env::consts::OS,
        "known_folders": known_folders_json,
        "recent": recent,
        "recent_count": recent_count,
        "drives": drives,
        "elapsed_ms": elapsed_ms,
        "note": "[VERIFIED BY TOOL] places come from the real host",
    });

    if !no_cache {
        win_places_cache_guard().insert(cache_key, value.clone(), Instant::now());
    }

    Ok(value)
}

// ---------------------------------------------------------------------------
// Short-TTL snapshot cache
// ---------------------------------------------------------------------------

/// Everything that changes what a `win_places` snapshot may contain. The
/// sandbox root is part of the key, so enabling, disabling, narrowing, or
/// moving the sandbox can never return entries from the previous root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WinPlacesCacheKey {
    sandbox_root: Option<PathBuf>,
    only_existing_recent: bool,
    recent_limit: usize,
    top_level_limit: usize,
}

fn win_places_cache_key(
    sandbox_root: Option<&Path>,
    only_existing_recent: bool,
    recent_limit: usize,
    top_level_limit: usize,
) -> WinPlacesCacheKey {
    WinPlacesCacheKey {
        // Canonicalise so equivalent spellings of the same root share a cache
        // entry while a genuinely different root never does.
        sandbox_root: sandbox_root.map(crate::policy::canonicalize_lossy),
        only_existing_recent,
        recent_limit,
        top_level_limit,
    }
}

struct CachedWinPlaces {
    value: Value,
    stored_at: Instant,
}

impl CachedWinPlaces {
    fn is_fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.stored_at) < WIN_PLACES_CACHE_TTL
    }
}

#[derive(Default)]
struct WinPlacesCache {
    entries: HashMap<WinPlacesCacheKey, CachedWinPlaces>,
}

impl WinPlacesCache {
    fn get(&mut self, key: &WinPlacesCacheKey, now: Instant) -> Option<Value> {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| !entry.is_fresh(now))
        {
            self.entries.remove(key);
        }
        self.entries.get(key).map(|entry| entry.value.clone())
    }

    fn insert(&mut self, key: WinPlacesCacheKey, value: Value, now: Instant) {
        self.entries.retain(|_, entry| entry.is_fresh(now));
        if !self.entries.contains_key(&key) && self.entries.len() >= WIN_PLACES_CACHE_MAX_ENTRIES {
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
            CachedWinPlaces {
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

static WIN_PLACES_CACHE: OnceLock<Mutex<WinPlacesCache>> = OnceLock::new();

fn win_places_cache() -> &'static Mutex<WinPlacesCache> {
    WIN_PLACES_CACHE.get_or_init(|| Mutex::new(WinPlacesCache::default()))
}

fn win_places_cache_guard() -> MutexGuard<'static, WinPlacesCache> {
    win_places_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Re-apply SEC-05 and sandbox containment to recent entries served from the
/// cache, then keep `recent_count` consistent with what is actually returned.
fn enforce_cached_recent_guards(value: &mut Value, sandbox_root: Option<&Path>) {
    let Some(recent) = value.get_mut("recent").and_then(Value::as_array_mut) else {
        return;
    };

    recent.retain(|entry| {
        entry
            .get("target")
            .and_then(Value::as_str)
            .is_some_and(|target| recent_path_allowed(Path::new(target), sandbox_root))
    });

    let count = recent.len();
    if let Some(object) = value.as_object_mut() {
        object.insert("recent_count".to_string(), json!(count));
    }
}

/// Drop every cached snapshot, for tests that need a clean slate.
#[cfg(test)]
fn clear_win_places_cache() {
    win_places_cache_guard().clear();
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

fn bool_arg(args: &Value, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

fn limited_usize_arg(
    args: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => {
            if let Some(raw) = value.as_u64() {
                let raw = usize::try_from(raw).unwrap_or(usize::MAX);
                return Ok(raw.clamp(min, max));
            }
            if let Some(raw) = value.as_i64() {
                let raw = usize::try_from(raw.max(0)).unwrap_or(usize::MAX);
                return Ok(raw.clamp(min, max));
            }
            Err(format!("{key} must be an integer"))
        }
    }
}

// ---------------------------------------------------------------------------
// Known folders
// ---------------------------------------------------------------------------

fn known_folders_json() -> Value {
    let mut map = Map::new();
    for (key, path) in known_folders() {
        map.insert(key, Value::String(path_to_string(&path)));
    }
    Value::Object(map)
}

fn known_folders() -> BTreeMap<String, PathBuf> {
    known_folders_with(std::env::consts::OS, |key| std::env::var(key).ok())
}

/// Resolve existing known folders for `os` using an injectable environment so
/// the lookup is deterministic in tests.
fn known_folders_with<F>(os: &str, get_env: F) -> BTreeMap<String, PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    known_folders_with_android_root(os, get_env, Path::new(ANDROID_STORAGE_ROOT))
}

fn known_folders_with_android_root<F>(
    os: &str,
    get_env: F,
    android_storage_root: &Path,
) -> BTreeMap<String, PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = BTreeMap::new();

    let home_var = if os == "windows" {
        get_env("USERPROFILE").or_else(|| get_env("HOME"))
    } else {
        get_env("HOME")
    };
    let home = home_var
        .filter(|value| !value.trim().is_empty())
        .and_then(|value| normalize_existing_dir(Path::new(&value)));

    if let Some(ref home) = home {
        out.insert("home".to_string(), home.clone());
    }

    if os == "android" {
        if let Some(storage) = normalize_existing_dir(android_storage_root) {
            for &(key, folder) in ANDROID_KNOWN_FOLDERS {
                if let Some(path) = normalize_existing_dir(&storage.join(folder)) {
                    out.insert(key.to_string(), path);
                }
            }
        }
        return out;
    }

    let Some(home) = home else {
        return out;
    };

    if os == "windows" {
        for &(key, folder) in KNOWN_FOLDER_FALLBACKS {
            if let Some(path) = normalize_existing_dir(&home.join(folder)) {
                out.insert(key.to_string(), path);
            }
        }
        return out;
    }

    let xdg = xdg_known_folders(&home, &get_env);
    for &(key, fallback) in KNOWN_FOLDER_FALLBACKS {
        let fallback = unix_fallback_name(os, key, fallback);
        let candidate = xdg.get(key).cloned().unwrap_or_else(|| home.join(fallback));
        if let Some(path) = normalize_existing_dir(&candidate) {
            out.insert(key.to_string(), path);
        }
    }

    out
}

/// macOS calls the video folder "Movies"; Linux/XDG calls it "Videos".
fn unix_fallback_name<'a>(os: &str, key: &str, default: &'a str) -> &'a str {
    if os == "macos" && key == "videos" {
        "Movies"
    } else {
        default
    }
}

fn xdg_known_folders<F>(home: &Path, get_env: &F) -> BTreeMap<String, PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut raw = BTreeMap::new();

    let config_home = get_env("XDG_CONFIG_HOME")
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(contents) = fs::read_to_string(config_home.join("user-dirs.dirs")) {
        raw.extend(parse_user_dirs(&contents, home));
    }

    // Environment variables take precedence over user-dirs.dirs.
    for &(_, env_key) in XDG_DIR_VARS {
        if let Some(path) = get_env(env_key).and_then(|value| expand_user_dir_value(&value, home)) {
            raw.insert(env_key.to_string(), path);
        }
    }

    let mut out = BTreeMap::new();
    for &(key, env_key) in XDG_DIR_VARS {
        if let Some(path) = raw
            .get(env_key)
            .and_then(|path| normalize_existing_dir(path))
        {
            out.insert(key.to_string(), path);
        }
    }
    out
}

fn parse_user_dirs(contents: &str, home: &Path) -> BTreeMap<String, PathBuf> {
    let mut raw = BTreeMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(path) = expand_user_dir_value(value, home) {
            raw.insert(key.to_string(), path);
        }
    }
    raw
}

fn expand_user_dir_value(raw: &str, home: &Path) -> Option<PathBuf> {
    let value = raw.trim();
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    let value = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .unwrap_or(value);

    if value.is_empty() {
        return None;
    }

    let expanded = if value == "$HOME" || value == "${HOME}" {
        home.to_path_buf()
    } else if let Some(rest) = value
        .strip_prefix("$HOME/")
        .or_else(|| value.strip_prefix("${HOME}/"))
    {
        home.join(rest)
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    };

    Some(if expanded.is_absolute() {
        expanded
    } else {
        home.join(expanded)
    })
}

/// Return a canonicalised copy of `path` only when it is an existing
/// directory, matching the reference's "only existing folders" behaviour.
fn normalize_existing_dir(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    Some(normalize_path(path))
}

fn normalize_path(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(canonical) => strip_verbatim_prefix(canonical),
        Err(_) => path.to_path_buf(),
    }
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Drives / mounts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DiskSnapshot {
    root: PathBuf,
    kind: &'static str,
    total_space: u64,
    available_space: u64,
    is_removable: bool,
}

/// v0.7.6 omits removable drives whose size could not be read
/// (`total_space == 0`), but keeps fixed drives even when their size is unknown.
fn should_keep_disk(is_removable: bool, total_space: u64) -> bool {
    !is_removable || total_space > 0
}

fn has_mount_prefix(mount: &Path, prefixes: &[&str]) -> bool {
    let text = mount.to_string_lossy();
    prefixes.iter().any(|prefix| {
        text == *prefix
            || text
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn is_android_system_mount(mount: &Path) -> bool {
    has_mount_prefix(mount, ANDROID_SKIP_MOUNT_PREFIXES)
}

fn is_linux_system_mount(mount: &Path) -> bool {
    has_mount_prefix(mount, LINUX_SKIP_MOUNT_PREFIXES)
}

/// Returns true for noisy macOS APFS/device system mounts that should be
/// hidden from `win_places` drives while keeping `/`, `/System/Volumes/Data`,
/// and `/Volumes/*`.
fn is_macos_system_mount(mount: &Path) -> bool {
    has_mount_prefix(mount, MACOS_SKIP_MOUNT_PREFIXES)
}

fn drives_overview(top_level_limit: usize) -> Vec<Value> {
    let disks = Disks::new_with_refreshed_list();
    let mut snapshots = Vec::new();
    let mut seen = HashSet::new();

    for disk in disks.list() {
        let root = disk.mount_point().to_path_buf();
        if cfg!(target_os = "android") && is_android_system_mount(&root) {
            continue;
        }
        if cfg!(target_os = "linux") && is_linux_system_mount(&root) {
            continue;
        }
        if cfg!(target_os = "macos") && is_macos_system_mount(&root) {
            continue;
        }
        if !seen.insert(display_root(&root).to_ascii_lowercase()) {
            continue;
        }
        let kind = if cfg!(windows) {
            if disk.is_removable() {
                "removable"
            } else {
                "fixed"
            }
        } else {
            "posix"
        };
        snapshots.push(DiskSnapshot {
            root,
            kind,
            total_space: disk.total_space(),
            available_space: disk.available_space(),
            is_removable: disk.is_removable(),
        });
    }

    append_wsl_mounts(&mut snapshots);
    disk_entries(&snapshots, top_level_limit)
}

/// Add `/mnt/[a-z]` Windows drive mounts when running inside WSL2.
fn append_wsl_mounts(snapshots: &mut Vec<DiskSnapshot>) {
    if !cfg!(target_os = "linux") || !Path::new("/mnt/c").is_dir() {
        return;
    }

    let existing: HashSet<PathBuf> = snapshots.iter().map(|disk| &disk.root).cloned().collect();
    for root in wsl_mount_roots(Path::new("/mnt")) {
        if !existing.contains(&root) {
            snapshots.push(DiskSnapshot {
                root,
                kind: "wsl_mount",
                total_space: 0,
                available_space: 0,
                is_removable: false,
            });
        }
    }
}

fn wsl_mount_roots(mnt_root: &Path) -> Vec<PathBuf> {
    (b'a'..=b'z')
        .map(char::from)
        .map(|letter| mnt_root.join(letter.to_string()))
        .filter(|root| root.is_dir())
        .collect()
}

fn disk_entries(disks: &[DiskSnapshot], top_level_limit: usize) -> Vec<Value> {
    let mut kept: Vec<&DiskSnapshot> = disks
        .iter()
        .filter(|disk| should_keep_disk(disk.is_removable, disk.total_space))
        .collect();
    kept.sort_by_key(|disk| display_root(&disk.root).to_ascii_lowercase());

    kept.into_iter()
        .map(|disk| {
            let has_size = disk.total_space > 0;
            json!({
                "root": display_root(&disk.root),
                "type": disk.kind,
                "total_gb": has_size.then_some(round_gb(disk.total_space)),
                "free_gb": has_size.then_some(round_gb(disk.available_space)),
                "top_dirs": top_level_dirs(&disk.root, top_level_limit),
            })
        })
        .collect()
}

fn display_root(root: &Path) -> String {
    let text = root.to_string_lossy();
    if cfg!(windows) && text.len() == 2 && text.ends_with(':') {
        format!("{text}\\")
    } else {
        text.into_owned()
    }
}

fn round_gb(bytes: u64) -> f64 {
    ((bytes as f64 / GIB) * 100.0).round() / 100.0
}

/// Directories that v0.7.6 hides from a drive root: every `$*` system
/// directory (`$SysReset`, `$WinREAgent`, `$Recycle.Bin`, ...) plus a few
/// well-known non-`$` maintenance folders.
fn should_skip_top_level(name: &str) -> bool {
    if name.starts_with('$') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    SKIP_TOP_LEVEL.contains(&lower.as_str())
}

fn top_level_dirs(root: &Path, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }

    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };

    let mut dirs: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !should_skip_top_level(name))
        .collect();

    dirs.sort_by_key(|name| name.to_ascii_lowercase());
    dirs.truncate(limit);
    dirs
}

// ---------------------------------------------------------------------------
// Recent files (Windows .lnk shortcuts)
// ---------------------------------------------------------------------------

fn recent_files_with_sandbox(
    limit: usize,
    only_existing: bool,
    sandbox_root: Option<&Path>,
) -> Vec<Value> {
    if cfg!(target_os = "macos") {
        return macos_recent_files_with_sandbox(limit, only_existing, sandbox_root);
    }
    let Some(directory) = recent_directory() else {
        return Vec::new();
    };
    recent_files_from_dir_with_sandbox(&directory, limit, only_existing, sandbox_root)
}

/// Recent entries are read-only metadata, but they must not become a sandbox
/// escape or expose credential/config paths (SEC-05).
fn recent_path_allowed(path: &Path, sandbox_root: Option<&Path>) -> bool {
    if crate::policy::is_sensitive_read_path(path) {
        return false;
    }
    let Some(root) = sandbox_root else {
        return true;
    };
    let root = crate::policy::canonicalize_lossy(root);
    let path = crate::policy::canonicalize_lossy(path);
    crate::policy::path_contains(&root, &path)
}

#[cfg(target_os = "macos")]
fn macos_recent_files_with_sandbox(
    limit: usize,
    only_existing: bool,
    sandbox_root: Option<&Path>,
) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(stdout) = run_mdfind_recent(std::time::Duration::from_millis(2_500)) else {
        return Vec::new();
    };
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    parse_macos_recent_files_with_sandbox(
        &stdout,
        limit,
        only_existing,
        home.as_deref(),
        sandbox_root,
    )
}

#[cfg(not(target_os = "macos"))]
fn macos_recent_files_with_sandbox(
    _limit: usize,
    _only_existing: bool,
    _sandbox_root: Option<&Path>,
) -> Vec<Value> {
    Vec::new()
}

#[cfg(target_os = "macos")]
fn run_mdfind_recent(timeout: std::time::Duration) -> Option<String> {
    use std::process::{Command, Stdio};

    let mut child = Command::new("/usr/bin/mdfind")
        .arg("kMDItemLastUsedDate >= $time.today(-14)")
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

/// Returns true when a macOS Spotlight path is hidden or inside an internal
/// system/user `Library` directory.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_macos_internal_recent_path(path: &Path, home: Option<&Path>) -> bool {
    if path.as_os_str().is_empty() {
        return true;
    }
    if path.components().any(|component| match component {
        std::path::Component::Normal(part) => part.to_string_lossy().starts_with('.'),
        _ => false,
    }) {
        return true;
    }
    if path.starts_with("/Library") || path.starts_with("/System") {
        return true;
    }
    if let Some(home) = home {
        if path.starts_with(home.join("Library")) {
            return true;
        }
    }
    let mut comps = path.components();
    if let (
        Some(std::path::Component::RootDir),
        Some(std::path::Component::Normal(users)),
        Some(std::path::Component::Normal(_user)),
        Some(std::path::Component::Normal(lib)),
    ) = (comps.next(), comps.next(), comps.next(), comps.next())
    {
        if users == "Users" && lib == "Library" {
            return true;
        }
    }
    false
}

/// Parse newline-delimited `/usr/bin/mdfind` paths into `win_places` recent-file
/// entries, filtering hidden and `Library` internal files.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_macos_recent_files(
    output: &str,
    limit: usize,
    only_existing: bool,
    home: Option<&Path>,
) -> Vec<Value> {
    let sandbox_root = crate::node_tools::active_sandbox_root();
    parse_macos_recent_files_with_sandbox(
        output,
        limit,
        only_existing,
        home,
        sandbox_root.as_deref(),
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_macos_recent_files_with_sandbox(
    output: &str,
    limit: usize,
    only_existing: bool,
    home: Option<&Path>,
    sandbox_root: Option<&Path>,
) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }

    let scan_cap = limit.saturating_mul(20).max(200);
    let mut seen = HashSet::new();
    let mut candidates: Vec<(SystemTime, PathBuf, bool, bool)> = Vec::new();

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if is_macos_internal_recent_path(&path, home) {
            continue;
        }
        if !recent_path_allowed(&path, sandbox_root) {
            continue;
        }
        if !seen.insert(trimmed.to_string()) {
            continue;
        }
        let exists = path.exists();
        if only_existing && !exists {
            continue;
        }
        let is_dir = exists && path.is_dir();
        let modified = fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        candidates.push((modified, path, exists, is_dir));
        if candidates.len() >= scan_cap {
            break;
        }
    }

    candidates.sort_by_key(|left| std::cmp::Reverse(left.0));
    candidates.truncate(limit);

    candidates
        .into_iter()
        .map(|(modified, path, exists, is_dir)| {
            let target = path_to_string(&path);
            let name = path
                .file_name()
                .filter(|name| !name.is_empty())
                .map_or_else(
                    || target.clone(),
                    |name| name.to_string_lossy().into_owned(),
                );
            json!({
                "name": name,
                "target": target,
                "exists": exists,
                "is_dir": is_dir,
                "mtime": round_seconds(modified),
            })
        })
        .collect()
}

fn recent_directory() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    std::env::var_os("APPDATA")
        .filter(|appdata| !appdata.is_empty())
        .map(PathBuf::from)
        .map(|appdata| appdata.join("Microsoft").join("Windows").join("Recent"))
}

#[cfg(test)]
fn recent_files_from_dir(directory: &Path, limit: usize, only_existing: bool) -> Vec<Value> {
    let sandbox_root = crate::node_tools::active_sandbox_root();
    recent_files_from_dir_with_sandbox(directory, limit, only_existing, sandbox_root.as_deref())
}

fn recent_files_from_dir_with_sandbox(
    directory: &Path,
    limit: usize,
    only_existing: bool,
    sandbox_root: Option<&Path>,
) -> Vec<Value> {
    if limit == 0 || !directory.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut candidates: Vec<(SystemTime, PathBuf, String)> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if !name.to_ascii_lowercase().ends_with(".lnk") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        candidates.push((modified, entry.path(), name.into_owned()));
    }
    candidates.sort_by_key(|left| std::cmp::Reverse(left.0));

    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for (modified, link_path, link_name) in candidates {
        let Some(target) = parse_lnk(&link_path) else {
            continue;
        };
        let target_path = Path::new(&target);
        if !recent_path_allowed(target_path, sandbox_root) {
            continue;
        }
        let dedupe_key = if cfg!(windows) {
            target.to_ascii_lowercase()
        } else {
            target.clone()
        };
        if !seen.insert(dedupe_key) {
            continue;
        }

        let exists = target_path.exists();
        if only_existing && !exists {
            continue;
        }

        let name = target_path
            .file_name()
            .filter(|name| !name.is_empty())
            .map_or_else(
                || strip_lnk_suffix(&link_name).to_string(),
                |name| name.to_string_lossy().into_owned(),
            );

        results.push(json!({
            "name": name,
            "target": target,
            "exists": exists,
            "is_dir": exists && target_path.is_dir(),
            "mtime": round_seconds(modified),
        }));
        if results.len() >= limit {
            break;
        }
    }
    results
}

fn strip_lnk_suffix(name: &str) -> &str {
    let split = name.len().saturating_sub(4);
    match (name.get(..split), name.get(split..)) {
        (Some(prefix), Some(suffix)) if suffix.eq_ignore_ascii_case(".lnk") => prefix,
        _ => name,
    }
}

fn round_seconds(time: SystemTime) -> f64 {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    (seconds * 1000.0).round() / 1000.0
}

fn parse_lnk(path: &Path) -> Option<String> {
    let mut reader = fs::File::open(path).ok()?.take(LNK_MAX_BYTES);
    let mut data = Vec::new();
    reader.read_to_end(&mut data).ok()?;
    parse_lnk_bytes(&data)
}

/// Extract the local target path from the bytes of an MS-SHLLINK file.
fn parse_lnk_bytes(data: &[u8]) -> Option<String> {
    if data.len() < LNK_HEADER_SIZE {
        return None;
    }
    if read_u32(data, 0)? != LNK_HEADER_SIZE as u32 {
        return None;
    }
    if data.get(4..20)? != LNK_CLSID.as_slice() {
        return None;
    }

    let link_flags = read_u32(data, 20)?;
    let mut position = LNK_HEADER_SIZE;
    if (link_flags & FLAG_HAS_LINK_TARGET_ID_LIST) != 0 {
        let id_list_size = read_u16(data, position)? as usize;
        position = position.checked_add(2)?.checked_add(id_list_size)?;
        if position > data.len() {
            return None;
        }
    }
    if (link_flags & FLAG_HAS_LINK_INFO) == 0 || position.checked_add(28)? > data.len() {
        return None;
    }

    let link_info_start = position;
    let link_info_size = read_u32(data, link_info_start)? as usize;
    let link_info_header_size = read_u32(data, link_info_start + 4)? as usize;
    let link_info_flags = read_u32(data, link_info_start + 8)?;
    let link_info_end = link_info_start.checked_add(link_info_size)?;
    if link_info_size < 28 || link_info_end > data.len() {
        return None;
    }
    // Bit 0 of LinkInfoFlags = VolumeIDAndLocalBasePath.
    if (link_info_flags & 0x01) == 0 {
        return None;
    }

    let link_info = &data[link_info_start..link_info_end];
    let local_base_offset = read_u32(link_info, 16)? as usize;
    let common_suffix_offset = read_u32(link_info, 24)? as usize;

    let mut target = String::new();
    if link_info_header_size >= 0x24 && link_info.len() >= 36 {
        let unicode_base_offset = read_u32(link_info, 28)? as usize;
        let unicode_suffix_offset = read_u32(link_info, 32)? as usize;
        if unicode_base_offset != 0 {
            let base = read_utf16(link_info, unicode_base_offset)?;
            let suffix = if unicode_suffix_offset != 0 {
                read_utf16(link_info, unicode_suffix_offset)?
            } else {
                String::new()
            };
            target = format!("{base}{suffix}").trim().to_string();
        }
    }

    if target.is_empty() && local_base_offset != 0 {
        let base = read_cstr(link_info, local_base_offset)?;
        let suffix = if common_suffix_offset != 0 {
            read_cstr(link_info, common_suffix_offset)?
        } else {
            String::new()
        };
        target = format!("{base}{suffix}").trim().to_string();
    }

    if target.is_empty() {
        None
    } else {
        Some(target)
    }
}

fn read_u16(buffer: &[u8], offset: usize) -> Option<u16> {
    let bytes = buffer.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u32(buffer: &[u8], offset: usize) -> Option<u32> {
    let bytes = buffer.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_cstr(buffer: &[u8], offset: usize) -> Option<String> {
    let rest = buffer.get(offset..)?;
    let end = rest
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(rest.len());
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

fn read_utf16(buffer: &[u8], offset: usize) -> Option<String> {
    let rest = buffer.get(offset..)?;
    let mut units = Vec::new();
    let mut index = 0;
    while index + 1 < rest.len() {
        let unit = u16::from_le_bytes([rest[index], rest[index + 1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
        index += 2;
    }
    Some(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-win-places-{tag}-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct ScopedHomeEnv {
        previous_home: Option<std::ffi::OsString>,
        previous_profile: Option<std::ffi::OsString>,
    }

    impl ScopedHomeEnv {
        fn install(home: &Path) -> Self {
            let env = Self {
                previous_home: std::env::var_os("HOME"),
                previous_profile: std::env::var_os("USERPROFILE"),
            };
            std::env::set_var("HOME", home.as_os_str());
            std::env::set_var("USERPROFILE", home.as_os_str());
            env
        }
    }

    impl Drop for ScopedHomeEnv {
        fn drop(&mut self) {
            match self.previous_home.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match self.previous_profile.take() {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    fn env_value(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn make_ansi_lnk(target: &str) -> Vec<u8> {
        let mut data = vec![0u8; LNK_HEADER_SIZE];
        data[0..4].copy_from_slice(&(LNK_HEADER_SIZE as u32).to_le_bytes());
        data[4..20].copy_from_slice(&LNK_CLSID);
        data[20..24].copy_from_slice(&FLAG_HAS_LINK_INFO.to_le_bytes());

        let header_size = 0x1Cu32;
        let mut link_info = Vec::new();
        link_info.extend_from_slice(&0u32.to_le_bytes()); // size (patched below)
        link_info.extend_from_slice(&header_size.to_le_bytes());
        link_info.extend_from_slice(&0x01u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        link_info.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
        link_info.extend_from_slice(&header_size.to_le_bytes()); // LocalBasePathOffset
        link_info.extend_from_slice(&0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
        link_info.extend_from_slice(&0u32.to_le_bytes()); // CommonSuffixOffset
        link_info.extend_from_slice(target.as_bytes());
        link_info.push(0);

        let size = link_info.len() as u32;
        link_info[0..4].copy_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&link_info);
        data
    }

    fn make_unicode_lnk(target: &str) -> Vec<u8> {
        let mut data = vec![0u8; LNK_HEADER_SIZE];
        data[0..4].copy_from_slice(&(LNK_HEADER_SIZE as u32).to_le_bytes());
        data[4..20].copy_from_slice(&LNK_CLSID);
        data[20..24].copy_from_slice(&FLAG_HAS_LINK_INFO.to_le_bytes());

        let header_size = 0x24u32;
        let mut link_info = Vec::new();
        link_info.extend_from_slice(&0u32.to_le_bytes()); // size (patched below)
        link_info.extend_from_slice(&header_size.to_le_bytes());
        link_info.extend_from_slice(&0x01u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        link_info.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
        link_info.extend_from_slice(&0u32.to_le_bytes()); // LocalBasePathOffset
        link_info.extend_from_slice(&0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
        link_info.extend_from_slice(&0u32.to_le_bytes()); // CommonSuffixOffset
        link_info.extend_from_slice(&header_size.to_le_bytes()); // LocalBasePathOffsetUnicode
        link_info.extend_from_slice(&0u32.to_le_bytes()); // CommonSuffixOffsetUnicode
        for unit in target.encode_utf16() {
            link_info.extend_from_slice(&unit.to_le_bytes());
        }
        link_info.extend_from_slice(&0u16.to_le_bytes());

        let size = link_info.len() as u32;
        link_info[0..4].copy_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&link_info);
        data
    }

    #[test]
    fn tool_definition_documents_limits() {
        let tools = win_places_tool_definitions();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, "win_places");

        let properties = &tool.input_schema["properties"];
        for key in ["only_existing_recent", "recent_limit", "top_level_limit"] {
            assert!(
                properties.get(key).is_some(),
                "missing schema property: {key}"
            );
        }
        for key in ["refresh", "fresh", "no_cache"] {
            assert_eq!(
                properties[key]["type"].as_str(),
                Some("boolean"),
                "missing or invalid boolean schema property: {key}"
            );
        }
        assert_eq!(
            tool.input_schema["properties"]["recent_limit"]["maximum"],
            json!(100)
        );
        assert_eq!(
            tool.input_schema["properties"]["top_level_limit"]["minimum"],
            json!(0)
        );
        assert_eq!(tool.input_schema["additionalProperties"], json!(false));
    }

    #[test]
    fn filters_windows_dollar_system_directories() {
        let dir = TestDir::new("top-level");
        for name in [
            "$SysReset",
            "$WinREAgent",
            "$Recycle.Bin",
            "System Volume Information",
            "config.msi",
            "Recovery",
            "Normal",
            "Alpha",
        ] {
            fs::create_dir(dir.path.join(name)).expect("create top-level directory");
        }
        fs::write(dir.path.join("plain-file.txt"), b"not a directory").expect("write plain file");

        let dirs = top_level_dirs(&dir.path, DEFAULT_TOP_LEVEL_LIMIT);
        assert_eq!(dirs, vec!["Alpha".to_string(), "Normal".to_string()]);
        assert!(!dirs.iter().any(|name| name.starts_with('$')));

        assert_eq!(top_level_dirs(&dir.path, 1), vec!["Alpha".to_string()]);
        assert!(top_level_dirs(&dir.path, 0).is_empty());
        assert!(top_level_dirs(&dir.path.join("does-not-exist"), 30).is_empty());
    }

    #[test]
    fn omits_empty_removable_drives_but_keeps_fixed_drives() {
        assert!(!should_keep_disk(true, 0));
        assert!(should_keep_disk(true, 1));
        assert!(should_keep_disk(false, 0));

        let disks = [
            DiskSnapshot {
                root: PathBuf::from("C:\\"),
                kind: "fixed",
                total_space: 0,
                available_space: 0,
                is_removable: false,
            },
            DiskSnapshot {
                root: PathBuf::from("D:\\"),
                kind: "fixed",
                total_space: 2 * 1024 * 1024 * 1024,
                available_space: 1024 * 1024 * 1024,
                is_removable: false,
            },
            DiskSnapshot {
                root: PathBuf::from("E:\\"),
                kind: "removable",
                total_space: 0,
                available_space: 0,
                is_removable: true,
            },
            DiskSnapshot {
                root: PathBuf::from("F:\\"),
                kind: "removable",
                total_space: 1024 * 1024 * 1024,
                available_space: 512 * 1024 * 1024,
                is_removable: true,
            },
        ];

        let entries = disk_entries(&disks, 0);
        let roots: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry["root"].as_str())
            .collect();
        assert_eq!(roots, vec!["C:\\", "D:\\", "F:\\"]);

        assert_eq!(entries[0]["total_gb"], Value::Null);
        assert_eq!(entries[0]["free_gb"], Value::Null);
        assert_eq!(entries[1]["total_gb"], json!(2.0));
        assert_eq!(entries[1]["free_gb"], json!(1.0));
        assert_eq!(entries[2]["total_gb"], json!(1.0));
        assert_eq!(entries[2]["free_gb"], json!(0.5));
        assert_eq!(entries[0]["top_dirs"], json!([]));
    }

    #[test]
    fn resolves_windows_known_folders_from_userprofile() {
        let dir = TestDir::new("known-windows");
        let home = dir.path.join("user");
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Pictures",
            "Videos",
            "Music",
        ] {
            fs::create_dir_all(home.join(name)).expect("create known folder");
        }

        let env = BTreeMap::from([("USERPROFILE".to_string(), env_value(&home))]);
        let folders = known_folders_with("windows", |key| env.get(key).cloned());

        assert_eq!(folders.len(), 7);
        assert_eq!(folders["home"], normalize_path(&home));
        for &(key, name) in KNOWN_FOLDER_FALLBACKS {
            assert_eq!(
                folders[key],
                normalize_path(&home.join(name)),
                "wrong path for {key}"
            );
        }
    }

    #[test]
    fn omits_known_folders_that_do_not_exist() {
        let dir = TestDir::new("known-missing");
        let home = dir.path.join("home");
        fs::create_dir_all(home.join("Desktop")).expect("create desktop");

        let env = BTreeMap::from([("USERPROFILE".to_string(), env_value(&home))]);
        let folders = known_folders_with("windows", |key| env.get(key).cloned());

        assert_eq!(folders.len(), 2);
        assert!(folders.contains_key("home"));
        assert!(folders.contains_key("desktop"));
        assert!(!folders.contains_key("documents"));
        assert!(!folders.contains_key("downloads"));
    }

    #[test]
    fn filters_android_system_mounts_and_resolves_android_storage_folders() {
        for skip in [
            "/apex",
            "/apex/com.android.art",
            "/system",
            "/system/bin",
            "/vendor/etc",
            "/product/app",
            "/odm/lib",
            "/dev/pts",
            "/proc/1",
            "/sys/fs",
        ] {
            assert!(
                is_android_system_mount(Path::new(skip)),
                "expected system mount to be skipped: {skip}"
            );
        }
        for keep in ["/storage/emulated/0", "/data", "/sdcard", "/systematic"] {
            assert!(
                !is_android_system_mount(Path::new(keep)),
                "expected user mount to be kept: {keep}"
            );
        }

        let dir = TestDir::new("android-known");
        let home = dir.path.join("files");
        let storage = dir.path.join("storage");
        fs::create_dir_all(&home).unwrap();
        for name in [
            "Download",
            "DCIM",
            "Pictures",
            "Documents",
            "Music",
            "Movies",
        ] {
            fs::create_dir_all(storage.join(name)).unwrap();
        }
        let env = BTreeMap::from([("HOME".to_string(), env_value(&home))]);
        let folders =
            known_folders_with_android_root("android", |key| env.get(key).cloned(), &storage);
        assert_eq!(folders["home"], normalize_path(&home));
        assert_eq!(
            folders["downloads"],
            normalize_path(&storage.join("Download"))
        );
        assert_eq!(folders["dcim"], normalize_path(&storage.join("DCIM")));
        assert_eq!(
            folders["pictures"],
            normalize_path(&storage.join("Pictures"))
        );
        assert_eq!(
            folders["documents"],
            normalize_path(&storage.join("Documents"))
        );
        assert_eq!(folders["music"], normalize_path(&storage.join("Music")));
        assert_eq!(folders["movies"], normalize_path(&storage.join("Movies")));
    }

    #[test]
    fn resolves_xdg_user_dirs_and_env_overrides() {
        let dir = TestDir::new("xdg");
        let home = dir.path.join("home");
        for name in ["Desktop", "Docs", "Photos", "Music", "Custom"] {
            fs::create_dir_all(home.join(name)).expect("create xdg folder");
        }
        let config = home.join(".config");
        fs::create_dir_all(&config).expect("create config dir");
        fs::write(
            config.join("user-dirs.dirs"),
            concat!(
                "# written by a desktop environment\n",
                "XDG_DESKTOP_DIR=\"$HOME/Desktop\"\n",
                "XDG_DOCUMENTS_DIR=\"$HOME/Docs\"\n",
                "XDG_DOWNLOAD_DIR=\"$HOME/Missing\"\n",
                "XDG_PICTURES_DIR=\"${HOME}/Photos\"\n",
                "XDG_MUSIC_DIR=\"$HOME/Music\"\n",
                "XDG_VIDEOS_DIR=\"$HOME/Videos\"\n",
                "MALFORMED LINE\n",
            ),
        )
        .expect("write user-dirs.dirs");

        let mut env = BTreeMap::new();
        env.insert("HOME".to_string(), env_value(&home));
        env.insert(
            "XDG_DOCUMENTS_DIR".to_string(),
            env_value(&home.join("Custom")),
        );

        let folders = known_folders_with("linux", |key| env.get(key).cloned());

        assert_eq!(folders["desktop"], normalize_path(&home.join("Desktop")));
        assert_eq!(folders["documents"], normalize_path(&home.join("Custom")));
        assert_eq!(folders["pictures"], normalize_path(&home.join("Photos")));
        assert_eq!(folders["music"], normalize_path(&home.join("Music")));
        assert!(!folders.contains_key("downloads"));
        assert!(!folders.contains_key("videos"));
        for path in folders.values() {
            assert!(path.is_dir(), "known folder is not a directory: {path:?}");
        }
    }

    #[test]
    fn resolves_macos_movies_fallback_for_videos() {
        let dir = TestDir::new("macos");
        let home = dir.path.join("home");
        fs::create_dir_all(home.join("Movies")).expect("create Movies");
        fs::create_dir_all(home.join("Desktop")).expect("create Desktop");

        let env = BTreeMap::from([("HOME".to_string(), env_value(&home))]);
        let folders = known_folders_with("macos", |key| env.get(key).cloned());

        assert_eq!(folders["videos"], normalize_path(&home.join("Movies")));
        assert_eq!(folders["desktop"], normalize_path(&home.join("Desktop")));
        assert!(!folders.contains_key("documents"));
    }

    #[test]
    fn parses_ansi_and_unicode_shell_link_targets() {
        assert_eq!(
            parse_lnk_bytes(&make_ansi_lnk(r"C:\Users\example\report.txt")).as_deref(),
            Some(r"C:\Users\example\report.txt")
        );
        assert_eq!(
            parse_lnk_bytes(&make_unicode_lnk(r"C:\Users\example\β-report.txt")).as_deref(),
            Some(r"C:\Users\example\β-report.txt")
        );

        assert!(parse_lnk_bytes(b"not a shell link").is_none());
        let mut bad_header = make_ansi_lnk("x");
        bad_header[0] = 0;
        assert!(parse_lnk_bytes(&bad_header).is_none());
    }

    #[test]
    fn recent_files_honour_existing_filter_dedupe_and_limit() {
        let dir = TestDir::new("recent");
        let recent = dir.path.join("Recent");
        fs::create_dir_all(&recent).expect("create recent dir");

        let first = dir.path.join("first.txt");
        let second = dir.path.join("second.txt");
        let missing = dir.path.join("missing.txt");
        fs::write(&first, b"first").expect("write first");
        fs::write(&second, b"second").expect("write second");

        fs::write(recent.join("first.lnk"), make_ansi_lnk(&env_value(&first)))
            .expect("write first lnk");
        fs::write(
            recent.join("duplicate.lnk"),
            make_unicode_lnk(&env_value(&first)),
        )
        .expect("write duplicate lnk");
        fs::write(
            recent.join("second.lnk"),
            make_ansi_lnk(&env_value(&second)),
        )
        .expect("write second lnk");
        fs::write(
            recent.join("missing.lnk"),
            make_ansi_lnk(&env_value(&missing)),
        )
        .expect("write missing lnk");
        fs::write(recent.join("notes.txt"), b"not a shortcut").expect("write notes");

        let existing = recent_files_from_dir(&recent, 20, true);
        assert_eq!(existing.len(), 2);
        for entry in &existing {
            assert_eq!(entry["exists"], json!(true));
            assert_eq!(entry["is_dir"], json!(false));
        }
        assert!(existing
            .iter()
            .any(|entry| entry["name"] == json!("first.txt")));
        assert!(existing
            .iter()
            .any(|entry| entry["name"] == json!("second.txt")));

        let all = recent_files_from_dir(&recent, 20, false);
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|entry| {
            entry["name"] == json!("missing.txt") && entry["exists"] == json!(false)
        }));

        assert_eq!(recent_files_from_dir(&recent, 1, false).len(), 1);
        assert!(recent_files_from_dir(&recent, 0, false).is_empty());
        assert!(recent_files_from_dir(&dir.path.join("absent"), 20, false).is_empty());
    }

    #[test]
    fn recent_files_respect_sandbox_and_sensitive_path_guards() {
        let dir = TestDir::new("recent-guards");
        let sandbox = dir.path.join("sandbox");
        let outside = dir.path.join("outside");
        fs::create_dir_all(&sandbox).expect("create sandbox");
        fs::create_dir_all(&outside).expect("create outside");
        let inside_file = sandbox.join("inside.txt");
        let outside_file = outside.join("outside.txt");
        fs::write(&inside_file, b"inside").expect("write inside");
        fs::write(&outside_file, b"outside").expect("write outside");

        assert!(recent_path_allowed(&inside_file, Some(&sandbox)));
        assert!(!recent_path_allowed(&outside_file, Some(&sandbox)));
        assert!(recent_path_allowed(&outside_file, None));

        let recent = dir.path.join("Recent");
        fs::create_dir_all(&recent).expect("create recent");
        fs::write(
            recent.join("inside.lnk"),
            make_ansi_lnk(&env_value(&inside_file)),
        )
        .expect("write inside link");
        fs::write(
            recent.join("outside.lnk"),
            make_ansi_lnk(&env_value(&outside_file)),
        )
        .expect("write outside link");

        let entries = recent_files_from_dir_with_sandbox(&recent, 20, true, Some(&sandbox));
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0]["name"], json!("inside.txt"));

        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let home = dir.path.join("home");
        fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");
        let key = home.join(".ssh/id_rsa");
        fs::write(&key, b"PRIVATE KEY").expect("write key");
        let _env = ScopedHomeEnv::install(&home);
        assert!(!recent_path_allowed(&key, None));
    }

    #[test]
    fn wsl_mount_roots_only_include_existing_letters() {
        let dir = TestDir::new("wsl-mounts");
        fs::create_dir(dir.path.join("c")).expect("create c");
        fs::create_dir(dir.path.join("e")).expect("create e");
        fs::write(dir.path.join("d"), b"a file, not a mount").expect("write d");

        let roots = wsl_mount_roots(&dir.path);
        assert_eq!(roots, vec![dir.path.join("c"), dir.path.join("e")]);
    }

    #[test]
    fn validates_and_clamps_arguments() {
        assert_eq!(
            limited_usize_arg(&json!({}), "recent_limit", 20, 1, 100).unwrap(),
            20
        );
        assert_eq!(
            limited_usize_arg(&json!({ "recent_limit": 0 }), "recent_limit", 20, 1, 100).unwrap(),
            1
        );
        assert_eq!(
            limited_usize_arg(
                &json!({ "top_level_limit": 1000 }),
                "top_level_limit",
                30,
                0,
                100
            )
            .unwrap(),
            100
        );
        assert_eq!(
            limited_usize_arg(&json!({ "recent_limit": -5 }), "recent_limit", 20, 1, 100).unwrap(),
            1
        );
        assert_eq!(
            limited_usize_arg(
                &json!({ "top_level_limit": -5 }),
                "top_level_limit",
                30,
                0,
                100
            )
            .unwrap(),
            0
        );
        assert!(limited_usize_arg(
            &json!({ "recent_limit": "many" }),
            "recent_limit",
            20,
            1,
            100
        )
        .is_err());
        assert!(bool_arg(
            &json!({ "only_existing_recent": "yes" }),
            "only_existing_recent",
            true
        )
        .is_err());
        assert!(!bool_arg(
            &json!({ "only_existing_recent": false }),
            "only_existing_recent",
            true
        )
        .unwrap());

        assert!(win_places(&json!([])).is_err());
        assert!(win_places(&json!({ "recent_limit": "many" })).is_err());
    }

    #[test]
    fn filters_linux_kernel_module_and_snap_mounts() {
        for skipped in [
            "/lib/modules",
            "/lib/modules/6.6.87.2-microsoft-standard-WSL2",
            "/usr/lib/modules",
            "/usr/lib/modules/6.6.87.2-microsoft-standard-WSL2",
            "/snap",
            "/snap/core22/123",
        ] {
            assert!(
                is_linux_system_mount(Path::new(skipped)),
                "expected {skipped} to be filtered out"
            );
        }

        for kept in [
            "/",
            "/home",
            "/mnt/c",
            "/mnt/d",
            "/snapshot",
            "/lib/modules-custom",
            "/usr/lib/modules-extra",
        ] {
            assert!(
                !is_linux_system_mount(Path::new(kept)),
                "expected {kept} to be kept"
            );
        }
    }

    #[test]
    fn filters_macos_system_mounts_while_keeping_root_data_and_volumes() {
        for skipped in [
            "/System/Volumes/VM",
            "/System/Volumes/Preboot",
            "/System/Volumes/Update",
            "/System/Volumes/Update/SFR/mnt1",
            "/System/Volumes/xarts",
            "/System/Volumes/iSCPreboot",
            "/System/Volumes/Hardware",
            "/System/Volumes/Recovery",
            "/System/Volumes/FieldService",
            "/System/Volumes/BaseSystem",
            "/dev",
            "/dev/fd",
        ] {
            assert!(
                is_macos_system_mount(Path::new(skipped)),
                "expected {skipped} to be filtered out"
            );
        }

        for kept in [
            "/",
            "/System/Volumes/Data",
            "/Volumes/Macintosh HD",
            "/Volumes/External",
            "/System/Volumes/DataCustom",
        ] {
            assert!(
                !is_macos_system_mount(Path::new(kept)),
                "expected {kept} to be kept"
            );
        }
    }

    #[test]
    fn macos_recent_files_filters_hidden_library_missing_and_limits() {
        let dir = TestDir::new("macos-recent");
        let home = dir.path.join("home");
        let docs = home.join("Documents");
        let user_lib = home.join("Library").join("Caches");
        let hidden_dir = home.join(".config");
        fs::create_dir_all(&docs).expect("create docs");
        fs::create_dir_all(&user_lib).expect("create user library");
        fs::create_dir_all(&hidden_dir).expect("create hidden dir");

        let report = docs.join("report.pdf");
        let notes = docs.join("notes.md");
        let missing = docs.join("deleted.txt");
        let hidden_file = docs.join(".DS_Store");
        let config_file = hidden_dir.join("app.toml");
        let cached_file = user_lib.join("index.db");

        fs::write(&report, b"pdf").expect("write report");
        fs::write(&notes, b"md").expect("write notes");
        fs::write(&hidden_file, b"ds").expect("write ds_store");
        fs::write(&config_file, b"toml").expect("write config");
        fs::write(&cached_file, b"db").expect("write cache");

        let mdfind_output = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            hidden_file.display(),
            config_file.display(),
            cached_file.display(),
            "/Library/Preferences/com.apple.plist",
            "/System/Library/CoreServices/Finder.app",
            report.display(),
            report.display(),
            missing.display(),
        );
        let mdfind_with_notes = format!("{mdfind_output}{}\n", notes.display());

        let existing = parse_macos_recent_files(&mdfind_with_notes, 20, true, Some(&home));
        assert_eq!(existing.len(), 2);
        assert!(existing.iter().any(|e| e["name"] == json!("report.pdf")));
        assert!(existing.iter().any(|e| e["name"] == json!("notes.md")));
        assert!(existing.iter().all(|e| e["exists"] == json!(true)));

        let all = parse_macos_recent_files(&mdfind_with_notes, 20, false, Some(&home));
        assert_eq!(all.len(), 3);
        assert!(all
            .iter()
            .any(|e| e["name"] == json!("deleted.txt") && e["exists"] == json!(false)));

        assert_eq!(
            parse_macos_recent_files(&mdfind_with_notes, 1, true, Some(&home)).len(),
            1
        );
        assert!(parse_macos_recent_files("", 20, true, Some(&home)).is_empty());
        assert!(parse_macos_recent_files(&mdfind_with_notes, 0, true, Some(&home)).is_empty());
    }

    // -----------------------------------------------------------------------
    // Snapshot cache
    // -----------------------------------------------------------------------

    static WIN_PLACES_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Serializes cache tests and clears the process-wide cache on entry and
    /// exit so no test observes another test's snapshot.
    struct WinPlacesCacheTestGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl WinPlacesCacheTestGuard {
        fn new() -> Self {
            let _lock = WIN_PLACES_CACHE_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            clear_win_places_cache();
            Self { _lock }
        }
    }

    impl Drop for WinPlacesCacheTestGuard {
        fn drop(&mut self) {
            clear_win_places_cache();
        }
    }

    fn cache_key_for(root: Option<&Path>) -> WinPlacesCacheKey {
        win_places_cache_key(root, true, DEFAULT_RECENT_LIMIT, DEFAULT_TOP_LEVEL_LIMIT)
    }

    #[test]
    fn cache_hit_within_ttl_and_refresh_aliases_bypass_it() {
        let _guard = WinPlacesCacheTestGuard::new();
        let dir = TestDir::new("cache-hit");
        let root = dir.path.join("sandbox");
        fs::create_dir_all(&root).expect("create sandbox root");

        win_places_cache_guard().insert(
            cache_key_for(Some(root.as_path())),
            json!({ "cache_test_marker": true }),
            Instant::now(),
        );

        let hit =
            win_places_with_sandbox(&json!({}), Some(root.as_path())).expect("cached win_places");
        assert_eq!(hit["cache_test_marker"], json!(true));

        for args in [
            json!({ "refresh": true }),
            json!({ "fresh": true }),
            json!({ "no_cache": true }),
        ] {
            // Re-seed before every case: `refresh`/`fresh` replace the cached
            // snapshot, so a single seed would make later cases vacuous.
            win_places_cache_guard().insert(
                cache_key_for(Some(root.as_path())),
                json!({ "cache_test_marker": true }),
                Instant::now(),
            );

            let fresh = win_places_with_sandbox(&args, Some(root.as_path()))
                .expect("fresh win_places snapshot");
            assert!(
                fresh.get("cache_test_marker").is_none(),
                "cache bypass failed for {args}"
            );
            assert_eq!(fresh["platform"], json!(std::env::consts::OS));

            if args["no_cache"].as_bool() == Some(true) {
                // `no_cache` bypasses reads but must not overwrite the seed.
                let cached = win_places_cache_guard()
                    .get(&cache_key_for(Some(root.as_path())), Instant::now())
                    .expect("seeded snapshot should still be cached");
                assert_eq!(cached["cache_test_marker"], json!(true));
            }
        }
    }

    #[test]
    fn expired_cache_entries_are_ignored() {
        let _guard = WinPlacesCacheTestGuard::new();
        let dir = TestDir::new("cache-expired");
        let root = dir.path.join("sandbox");
        fs::create_dir_all(&root).expect("create sandbox root");

        let key = cache_key_for(Some(root.as_path()));
        let stored_at = Instant::now();
        win_places_cache_guard().insert(
            key.clone(),
            json!({ "cache_test_marker": true }),
            stored_at,
        );

        // Probe with a synthetic post-TTL instant instead of subtracting from
        // `Instant::now()`, which can panic on hosts with very low uptime.
        let after_ttl = stored_at + WIN_PLACES_CACHE_TTL + Duration::from_secs(1);
        assert!(
            win_places_cache_guard().get(&key, after_ttl).is_none(),
            "expired snapshot must not be served"
        );
    }

    #[test]
    fn cache_entries_are_isolated_by_sandbox_root_and_parameters() {
        let _guard = WinPlacesCacheTestGuard::new();
        let dir = TestDir::new("cache-roots");
        let root_a = dir.path.join("sandbox-a");
        let root_b = dir.path.join("sandbox-b");
        fs::create_dir_all(&root_a).expect("create sandbox a");
        fs::create_dir_all(&root_b).expect("create sandbox b");

        win_places_cache_guard().insert(
            cache_key_for(Some(root_a.as_path())),
            json!({ "cache_test_marker": "root-a" }),
            Instant::now(),
        );

        // A different sandbox root must miss the cached entry entirely, so no
        // root-a path can leak into a root-b response.
        let other_root = win_places_with_sandbox(&json!({}), Some(root_b.as_path()))
            .expect("win_places for the other sandbox root");
        assert!(
            other_root.get("cache_test_marker").is_none(),
            "cached snapshot leaked across sandbox roots"
        );

        // Changing request parameters is a different key as well.
        let changed_limit =
            win_places_with_sandbox(&json!({ "recent_limit": 5 }), Some(root_a.as_path()))
                .expect("win_places with a different limit");
        assert!(
            changed_limit.get("cache_test_marker").is_none(),
            "cached snapshot leaked across request parameters"
        );

        // The original key still hits.
        let same_root =
            win_places_with_sandbox(&json!({}), Some(root_a.as_path())).expect("cached win_places");
        assert_eq!(same_root["cache_test_marker"], json!("root-a"));
    }

    #[test]
    fn cached_recent_entries_re_enforce_sandbox_and_sensitive_guards() {
        let _guard = WinPlacesCacheTestGuard::new();
        let dir = TestDir::new("cache-guards");
        let root = dir.path.join("sandbox");
        let outside = dir.path.join("outside");
        fs::create_dir_all(&root).expect("create sandbox");
        fs::create_dir_all(&outside).expect("create outside");

        let inside = root.join("inside.txt");
        let outside_file = outside.join("outside.txt");
        let sensitive_dir = root.join("RemoteHarnessMCP");
        let sensitive = sensitive_dir.join("orchestrator.json");
        fs::write(&inside, b"inside").expect("write inside");
        fs::write(&outside_file, b"outside").expect("write outside");
        fs::create_dir_all(&sensitive_dir).expect("create sensitive dir");
        fs::write(&sensitive, b"secret").expect("write sensitive file");

        let cached = json!({
            "platform": std::env::consts::OS,
            "known_folders": {},
            "recent": [
                { "name": "inside.txt", "target": env_value(&inside), "exists": true },
                { "name": "outside.txt", "target": env_value(&outside_file), "exists": true },
                { "name": "orchestrator.json", "target": env_value(&sensitive), "exists": true }
            ],
            "recent_count": 3,
            "drives": [],
            "elapsed_ms": 1,
            "note": "cached",
        });
        win_places_cache_guard().insert(
            cache_key_for(Some(root.as_path())),
            cached,
            Instant::now(),
        );

        let value =
            win_places_with_sandbox(&json!({}), Some(root.as_path())).expect("cached win_places");
        let recent = value["recent"].as_array().expect("recent array");
        assert_eq!(recent.len(), 1, "{recent:?}");
        assert_eq!(recent[0]["name"], json!("inside.txt"));
        assert_eq!(value["recent_count"], json!(1));
    }
}
