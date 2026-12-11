//! Filesystem write/edit tools plus the `batch_read` / `batch_edit`
//! multiplexers built on top of them.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use memchr::memmem;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::policy::NodePolicy;

pub const BATCH_READ_MAX_OPS: usize = 16;
pub const BATCH_EDIT_MAX_OPS: usize = 16;
/// Maximum file size (in bytes) that `read_file` will load into RAM (10 MiB).
pub const MAX_READ_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum file size (in bytes) that `edit_file` will load into RAM (16 MiB).
pub const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;

const BATCH_READ_DEFAULT_BUDGET_MS: i64 = 18_000;
const BATCH_READ_MAX_BUDGET_MS: i64 = 20_000;
const BATCH_READ_DEFAULT_MAX_CHARS: i64 = 40_000;
const BATCH_READ_MAX_CHARS: i64 = 200_000;
const BATCH_READ_DEFAULT_WORKERS: usize = 4;
const BATCH_READ_MAX_WORKERS: usize = 8;

const HEX: &[u8; 16] = b"0123456789abcdef";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum number of files kept by [`FileContentCache`].
const FILE_CACHE_MAX_ENTRIES: usize = 64;
/// Maximum total bytes of cached file text (16 MiB).
const FILE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// One cached file, fingerprinted with the metadata captured when it was read.
struct CachedFileContent {
    content: Arc<str>,
    etag: Arc<str>,
    len: u64,
    modified: SystemTime,
    /// Logical clock used for LRU eviction; larger is more recently used.
    last_used: u64,
    #[cfg(test)]
    hits: u64,
}

/// Deterministic strong ETag (`"sha256:<first-16-hex>-<len>"`) for cached file text.
fn compute_etag(data: &[u8]) -> Arc<str> {
    let digest = Sha256::digest(data);
    let mut hex16 = String::with_capacity(16);
    for byte in &digest[..8] {
        hex16.push(HEX[(byte >> 4) as usize] as char);
        hex16.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Arc::from(format!("sha256:{hex16}-{}", data.len()))
}

/// Bounded, thread-safe cache of file text keyed by canonicalized path.
///
/// Entries are only reused when both the file length and modification time
/// still match the values captured at insertion time. Callers must run the
/// policy checks (SEC-05 / sandbox) and `fs::metadata` before consulting the
/// cache; the cache itself performs no path validation.
struct FileContentCache {
    entries: HashMap<PathBuf, CachedFileContent>,
    total_bytes: usize,
    clock: u64,
}

impl FileContentCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Return the cached text and ETag when its fingerprint still matches,
    /// evicting a stale entry instead of leaving it to consume the byte budget.
    fn get(&mut self, key: &Path, len: u64, modified: SystemTime) -> Option<(Arc<str>, Arc<str>)> {
        let stale = {
            let entry = self.entries.get(key)?;
            entry.len != len || entry.modified != modified
        };
        if stale {
            self.remove(key);
            return None;
        }

        let tick = self.tick();
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        #[cfg(test)]
        {
            entry.hits += 1;
        }
        Some((Arc::clone(&entry.content), Arc::clone(&entry.etag)))
    }

    fn insert(
        &mut self,
        key: PathBuf,
        content: Arc<str>,
        len: u64,
        modified: SystemTime,
    ) -> Arc<str> {
        let etag = compute_etag(content.as_bytes());
        // A single oversized file can never fit in the byte budget.
        if content.len() > FILE_CACHE_MAX_BYTES {
            self.remove(&key);
            return etag;
        }

        let size = content.len();
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.content.len());
        }
        let tick = self.tick();
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.entries.insert(
            key,
            CachedFileContent {
                content,
                etag: Arc::clone(&etag),
                len,
                modified,
                last_used: tick,
                #[cfg(test)]
                hits: 0,
            },
        );
        self.evict_to_limits();
        etag
    }

    fn remove(&mut self, key: &Path) -> bool {
        if let Some(entry) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.content.len());
            true
        } else {
            false
        }
    }

    /// Drop the least-recently-used entries until both bounds are satisfied.
    fn evict_to_limits(&mut self) {
        while self.entries.len() > FILE_CACHE_MAX_ENTRIES || self.total_bytes > FILE_CACHE_MAX_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
    }
}

static FILE_CONTENT_CACHE: OnceLock<Mutex<FileContentCache>> = OnceLock::new();

fn file_content_cache() -> &'static Mutex<FileContentCache> {
    FILE_CONTENT_CACHE.get_or_init(|| Mutex::new(FileContentCache::new()))
}

fn file_cache_guard() -> std::sync::MutexGuard<'static, FileContentCache> {
    file_content_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Canonical cache key. `read_file` already required a successful
/// `fs::metadata` call, so canonicalization normally succeeds as well; when it
/// does not the caller bypasses the cache rather than caching a non-canonical
/// alias that explicit invalidation might miss.
fn file_cache_key(target: &Path) -> Option<PathBuf> {
    fs::canonicalize(target).ok()
}

/// Drop any cached text for `target`, both as supplied and after resolving
/// symlinks. Mutating tools call this after a successful on-disk write.
fn invalidate_file_cache(target: &Path) {
    let canonical = fs::canonicalize(target).ok();
    let mut cache = file_cache_guard();
    cache.remove(target);
    if let Some(canonical) = canonical {
        cache.remove(&canonical);
    }
}

/// Load `target` and its ETag through the cache when its mtime is available;
/// otherwise bypass the cache entirely. The caller has already enforced policy,
/// metadata and size limits.
fn cached_file_text(
    target: &Path,
    metadata: &fs::Metadata,
) -> Result<(Arc<str>, Arc<str>), String> {
    let Some(modified) = metadata.modified().ok() else {
        let raw = fs::read(target).map_err(|error| format!("read_file failed: {error}"))?;
        let content: Arc<str> = Arc::from(String::from_utf8_lossy(&raw).into_owned());
        let etag = compute_etag(content.as_bytes());
        return Ok((content, etag));
    };
    let len = metadata.len();
    let Some(key) = file_cache_key(target) else {
        let raw = fs::read(target).map_err(|error| format!("read_file failed: {error}"))?;
        let content: Arc<str> = Arc::from(String::from_utf8_lossy(&raw).into_owned());
        let etag = compute_etag(content.as_bytes());
        return Ok((content, etag));
    };

    if let Some(cached) = file_cache_guard().get(&key, len, modified) {
        return Ok(cached);
    }

    let raw = fs::read(target).map_err(|error| format!("read_file failed: {error}"))?;
    let content: Arc<str> = Arc::from(String::from_utf8_lossy(&raw).into_owned());
    // Only cache when the on-disk metadata still describes the bytes we read.
    let etag = if raw.len() as u64 == len && content.len() <= FILE_CACHE_MAX_BYTES {
        file_cache_guard().insert(key, Arc::clone(&content), len, modified)
    } else {
        compute_etag(content.as_bytes())
    };
    Ok((content, etag))
}

/// Lowercase SHA-256 of `data`, matching the Python tools' `sha256` field.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

/// Write `data` atomically: a unique temporary file in the target directory is
/// flushed, then renamed over `path`.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    atomic_write_with_mode(path, data, None)
}

fn atomic_write_with_mode(path: &Path, data: &[u8], mode: Option<u32>) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!(
            "parent directory does not exist: {}",
            parent.display()
        ));
    }

    for _ in 0..16 {
        let temporary = temporary_path(parent);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(data).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&temporary);
                    return Err(format!("write failed: {error}"));
                }
                drop(file);

                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Explicit caller mode wins; otherwise preserve the mode of
                    // the file being replaced, as the Python implementation does.
                    let effective = mode
                        .or_else(|| {
                            fs::metadata(path)
                                .ok()
                                .map(|metadata| metadata.permissions().mode() & 0o7777)
                        })
                        .unwrap_or(0o644);
                    let _ = fs::set_permissions(&temporary, fs::Permissions::from_mode(effective));
                }

                #[cfg(not(any(unix, windows)))]
                {
                    let _ = mode;
                }

                match fs::rename(&temporary, path) {
                    Ok(()) => {
                        #[cfg(windows)]
                        {
                            // Apply Windows read-only attribute AFTER rename so the
                            // rename itself (and cleanup on error) cannot fail with
                            // ACCESS_DENIED on a read-only temp file.
                            if let Some(mode) = mode {
                                if let Ok(metadata) = fs::metadata(path) {
                                    let mut permissions = metadata.permissions();
                                    permissions.set_readonly((mode & 0o200) == 0);
                                    let _ = fs::set_permissions(path, permissions);
                                }
                            }
                        }
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = fs::remove_file(&temporary);
                        return Err(format!("rename failed: {error}"));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("create temp file failed: {error}")),
        }
    }

    Err("create temp file failed: too many collisions".to_string())
}

/// Permission bits actually held by `path`, masked to the POSIX `0o777` range.
///
/// Windows has no POSIX mode bits, so its read-only attribute is translated to
/// the mode Python's `os.stat()` reports there (0444 or 0666).
fn effective_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777)
    }
    #[cfg(windows)]
    {
        fs::metadata(path).ok().map(|metadata| {
            if metadata.permissions().readonly() {
                0o444
            } else {
                0o666
            }
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Parse the `mode` argument: an octal string such as `"0644"` / `"644"` or an
/// integer, matching the Python tool's `_parse_mode`.
fn parse_mode(value: Option<&Value>) -> Result<Option<u32>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(_)) => Err("invalid mode".to_string()),
        Some(Value::Number(number)) => {
            let raw = number.as_i64().ok_or_else(|| "invalid mode".to_string())?;
            if raw < 0 {
                return Err("invalid mode".to_string());
            }
            u32::try_from(raw)
                .map(Some)
                .map_err(|_| "invalid mode".to_string())
        }
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let digits = text
                .strip_prefix("0o")
                .or_else(|| text.strip_prefix("0O"))
                .unwrap_or(text);
            u32::from_str_radix(digits, 8)
                .map(Some)
                .map_err(|_| format!("invalid mode: {text}"))
        }
        Some(_) => Err("invalid mode".to_string()),
    }
}

fn temporary_path(parent: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".rhm-tmp-{}-{nanos}-{sequence}",
        std::process::id()
    ))
}

/// `write_file` MCP tool implementation.
pub fn write_file(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let raw_path = required_path(args, "path")?;
    let content = match args.get("content") {
        None | Some(Value::Null) => return Err("content is required".to_string()),
        Some(Value::String(content)) => content,
        Some(_) => return Err("content must be a string".to_string()),
    };

    let requested_mode = parse_mode(args.get("mode"))?;
    let target = policy.resolve_path_checked(&raw_path)?;
    policy.check_write(&target, Some(&raw_path))?;

    let create_dirs = args
        .get("create_dirs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if create_dirs {
            fs::create_dir_all(parent).map_err(|error| format!("create_dirs failed: {error}"))?;
        } else if !parent.is_dir() {
            return Err(format!(
                "parent directory does not exist: {}",
                parent.display()
            ));
        }
    }

    let data = content.as_bytes();
    atomic_write_with_mode(&target, data, requested_mode)?;
    invalidate_file_cache(&target);

    let mut result = json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "bytes": data.len(),
        "sha256": sha256_hex(data),
    });

    if let Some(requested) = requested_mode {
        let effective = effective_mode(&target);
        result["mode"] = match effective {
            Some(mode) => Value::String(format!("0{mode:o}")),
            None => Value::Null,
        };

        if cfg!(windows) {
            result["mode_applied"] = json!(false);
            result["mode_note"] = json!(
                "Windows has no POSIX permission bits: chmod only toggles the \
                 read-only attribute, so the execute bit was not set. Run scripts \
                 through their interpreter (python script.py) or give them a \
                 recognised extension (.ps1/.bat/.cmd)."
            );
        } else {
            result["mode_applied"] = json!(effective == Some(requested));
        }
    }

    Ok(result)
}

/// `edit_file` MCP tool implementation (exact byte substring replacement).
pub fn edit_file(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let raw_path = required_path(args, "path")?;
    let old_string = match args.get("old_string") {
        Some(Value::String(old_string)) if !old_string.is_empty() => old_string,
        _ => {
            return Err("old_string is required and must be a non-empty string".to_string());
        }
    };
    let new_string = match args.get("new_string") {
        Some(Value::String(new_string)) => new_string,
        _ => return Err("new_string is required and must be a string".to_string()),
    };

    let target = policy.resolve_path_checked(&raw_path)?;
    policy.check_write(&target, Some(&raw_path))?;
    if !target.is_file() {
        return Err(format!(
            "[TOOL ERROR] File not found: {} -- does not exist, do not report it as real.",
            target.display()
        ));
    }

    let metadata = fs::metadata(&target).map_err(|error| format!("read failed: {error}"))?;
    if metadata.len() > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "edit_file failed: file size ({} bytes) exceeds {} byte limit; split the edit or use write_file for large files",
            metadata.len(),
            MAX_EDIT_FILE_BYTES
        ));
    }

    let raw = fs::read(&target).map_err(|error| format!("read failed: {error}"))?;
    if let Some(expected) = args
        .get("expected_sha256")
        .and_then(Value::as_str)
        .filter(|expected| !expected.is_empty())
    {
        let current = sha256_hex(&raw);
        if expected.trim().to_ascii_lowercase() != current {
            return Err("file changed since read (sha256 mismatch)".to_string());
        }
    }

    let old_bytes = old_string.as_bytes();
    let new_bytes = new_string.as_bytes();
    let matches = count_occurrences(&raw, old_bytes);
    if matches == 0 {
        return Err("old_string not found".to_string());
    }

    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if matches > 1 && !replace_all {
        return Err(format!("old_string is not unique ({matches} matches)"));
    }

    let replacements = if replace_all { matches } else { 1 };
    let data = if replace_all {
        replace_all_bytes(&raw, old_bytes, new_bytes)
    } else {
        replace_first_bytes(&raw, old_bytes, new_bytes).unwrap_or_else(|| raw.clone())
    };

    atomic_write(&target, &data)?;
    invalidate_file_cache(&target);
    Ok(json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "replacements": replacements,
        "sha256": sha256_hex(&data),
    }))
}

/// `list_dir` MCP tool implementation.
pub fn list_dir(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let target = match args.get("path").and_then(Value::as_str) {
        Some(path) => policy.resolve_path_checked(path)?,
        None => {
            // No explicit path means "the workspace"; still enforce the SEC-05
            // sensitive-path guard and the active sandbox because the policy
            // workspace may lie outside it (or inside a protected directory).
            let workspace = policy.workspace.clone();
            policy.check_read(&workspace)?;
            policy.check_sandbox_path(&workspace)?;
            workspace
        }
    };

    let mut entries = Vec::new();
    let read_dir = fs::read_dir(&target).map_err(|error| format!("read_dir failed: {error}"))?;
    for item in read_dir.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        let is_dir = item.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        entries.push(if is_dir { format!("{name}/") } else { name });
    }
    entries.sort();
    let count = entries.len();
    let content = entries.join("\n");

    Ok(json!({
        "path": target.to_string_lossy(),
        "entries": entries,
        "count": count,
        "content": content,
    }))
}

/// `read_file` MCP tool implementation.
///
/// Line ranges are 1-based and inclusive. When `start_line` is past the end of
/// the file the returned `content` is empty. The reported range is never
/// inverted: `end_line` is clamped to `total_lines` and then raised to at least
/// `start_line`, so a request such as `start_line=10` on a 3-line file reports
/// `start_line: 10, end_line: 10, total_lines: 3` with empty content.
///
/// Responses include a deterministic `etag` (`"sha256:<first-16-hex>-<len>"`).
/// When the optional `if_none_match` string matches the file's current `etag`
/// (after SEC-05 / sandbox and metadata checks succeed), a compact
/// `{ "path", "etag", "not_modified": true, "bytes" }` response is returned
/// without resending file content.
pub fn read_file(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    read_file_with_limit(policy, args, MAX_READ_FILE_BYTES)
}

fn read_file_with_limit(
    policy: &NodePolicy,
    args: &Value,
    max_bytes: u64,
) -> Result<Value, String> {
    let raw_path = required_path(args, "path")?;
    let target = policy.resolve_path_checked(&raw_path)?;
    let metadata = fs::metadata(&target).map_err(|error| format!("read_file failed: {error}"))?;
    if metadata.len() > max_bytes {
        return Err(format!(
            "read_file failed: file size ({} bytes) exceeds {} byte limit; inspect large files via read_media or bash_exec",
            metadata.len(),
            max_bytes
        ));
    }
    let (raw, etag) = cached_file_text(&target, &metadata)?;
    if let Some(if_none_match) = args
        .get("if_none_match")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if if_none_match == etag.as_ref() {
            return Ok(json!({
                "path": target.to_string_lossy(),
                "etag": etag.as_ref(),
                "not_modified": true,
                "bytes": metadata.len(),
            }));
        }
    }
    let content: &str = raw.as_ref();

    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|value| value as usize);

    let mut total_lines = 0usize;
    let est_cap = if end.is_some() {
        content.len().min(4096)
    } else {
        content.len().saturating_add(content.len() / 8)
    };
    let mut rendered = String::with_capacity(est_cap);
    for (index, line) in content.lines().enumerate() {
        let line_number = index + 1;
        total_lines = line_number;
        if line_number < start {
            continue;
        }
        if let Some(limit) = end {
            if line_number > limit {
                continue;
            }
        }
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        let _ =
            std::fmt::Write::write_fmt(&mut rendered, format_args!("{line_number:>4} | {line}"));
    }
    // `end_line` must never be reported below `start_line` (which happens when
    // the caller starts past EOF or supplies an end before the start). Clamping
    // to `total_lines` first keeps normal ranges exact; `max(start)` turns the
    // impossible range into an empty-but-ordered one instead of an inverted one.
    let end_line = end.unwrap_or(total_lines).min(total_lines).max(start);

    Ok(json!({
        "path": target.to_string_lossy(),
        "content": rendered,
        "start_line": start,
        "end_line": end_line,
        "total_lines": total_lines,
        "etag": etag.as_ref(),
    }))
}

#[derive(Debug)]
struct ReadOp {
    index: usize,
    id: String,
    tool: Option<String>,
    args: Option<Value>,
    error: Option<String>,
}

struct QueuedReadOp {
    index: usize,
    tool: String,
    args: Value,
}

fn serialized_char_len(entry: &Value) -> usize {
    serde_json::to_string(entry)
        .map(|serialized| serialized.chars().count())
        .unwrap_or(usize::MAX)
}

/// `batch_read` MCP tool implementation.
pub fn batch_read(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    batch_read_with_executor(policy, args, execute_read_op)
}

fn batch_read_with_executor<F>(
    policy: &NodePolicy,
    args: &Value,
    executor: F,
) -> Result<Value, String>
where
    F: Fn(&NodePolicy, &str, &Value) -> Result<Value, String> + Send + Sync + 'static,
{
    let started = Instant::now();
    let ops = args
        .get("ops")
        .and_then(Value::as_array)
        .ok_or_else(|| "ops must be a non-empty list of read-only operations".to_string())?;
    if ops.is_empty() {
        return Err("ops must be a non-empty list of read-only operations".to_string());
    }
    if ops.len() > BATCH_READ_MAX_OPS {
        return Err(format!("ops exceeds maximum of {BATCH_READ_MAX_OPS} items"));
    }

    let budget_ms = clamp_i64(
        args.get("time_budget_ms"),
        100,
        BATCH_READ_MAX_BUDGET_MS,
        BATCH_READ_DEFAULT_BUDGET_MS,
    );
    let max_total_chars = clamp_i64(
        args.get("max_total_chars"),
        1_000,
        BATCH_READ_MAX_CHARS,
        BATCH_READ_DEFAULT_MAX_CHARS,
    ) as usize;
    let concurrency_cap = clamp_i64(
        args.get("concurrency"),
        1,
        BATCH_READ_MAX_WORKERS as i64,
        BATCH_READ_DEFAULT_WORKERS as i64,
    ) as usize;
    let deadline = started + Duration::from_millis(budget_ms as u64);

    let parsed: Vec<ReadOp> = ops
        .iter()
        .enumerate()
        .map(|(index, raw)| parse_read_op(index, raw))
        .collect();

    let mut slots: Vec<Option<(Value, usize)>> = vec![None; parsed.len()];
    let mut queued = Vec::with_capacity(parsed.len());

    for op in &parsed {
        let Some(slot) = slots.get_mut(op.index) else {
            continue;
        };

        if let Some(error) = &op.error {
            let entry = json!({
                "id": op.id.clone(),
                "tool": op.tool.clone().unwrap_or_default(),
                "ok": false,
                "error": error,
            });
            let len = serialized_char_len(&entry);
            *slot = Some((entry, len));
            continue;
        }

        if Instant::now() >= deadline {
            let entry = json!({
                "id": op.id.clone(),
                "tool": op.tool.clone().unwrap_or_default(),
                "ok": false,
                "error": "cancelled: time_budget_ms exceeded before start",
            });
            let len = serialized_char_len(&entry);
            *slot = Some((entry, len));
            continue;
        }

        queued.push(QueuedReadOp {
            index: op.index,
            tool: op.tool.clone().unwrap_or_default(),
            args: op.args.clone().unwrap_or_else(|| json!({})),
        });
    }

    let cancelled = Arc::new(AtomicBool::new(false));
    let mut char_budget_exhausted = false;
    let mut time_budget_exhausted = false;

    if !queued.is_empty() {
        let mut pending = queued.len();
        let worker_count = queued.len().min(concurrency_cap);
        let tasks = Arc::new(queued);
        let next_index = Arc::new(AtomicUsize::new(0));
        let policy = Arc::new(policy.clone());
        let executor = Arc::new(executor);
        let (sender, receiver) = mpsc::channel::<(usize, Result<Value, String>)>();
        let mut handles = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let tasks = Arc::clone(&tasks);
            let next_index = Arc::clone(&next_index);
            let cancelled = Arc::clone(&cancelled);
            let policy = Arc::clone(&policy);
            let executor = Arc::clone(&executor);
            let sender = sender.clone();
            handles.push(thread::spawn(move || loop {
                if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                    cancelled.store(true, Ordering::Release);
                    break;
                }
                let pos = next_index.fetch_add(1, Ordering::AcqRel);
                let Some(task) = tasks.get(pos) else {
                    break;
                };
                if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                    cancelled.store(true, Ordering::Release);
                    break;
                }
                let result = executor(&policy, &task.tool, &task.args);
                if sender.send((task.index, result)).is_err() {
                    cancelled.store(true, Ordering::Release);
                    break;
                }
            }));
        }
        drop(sender);

        let mut prefix_idx = 0usize;
        let mut prefix_chars = 0usize;
        let mut prefix_has_entry = false;

        while pending > 0 {
            let now = Instant::now();
            if now >= deadline {
                time_budget_exhausted = true;
                cancelled.store(true, Ordering::Release);
                break;
            }
            match receiver.recv_timeout(deadline - now) {
                Ok((index, result)) => {
                    if let Some(slot) = slots.get_mut(index) {
                        let entry = read_result_entry(&parsed[index], result);
                        let len = serialized_char_len(&entry);
                        *slot = Some((entry, len));
                    }
                    pending -= 1;

                    while prefix_idx < slots.len() {
                        let Some((_, serialized_len)) = slots[prefix_idx].as_ref() else {
                            break;
                        };
                        let serialized_len = *serialized_len;
                        if !(prefix_chars.saturating_add(serialized_len) > max_total_chars
                            && prefix_has_entry)
                        {
                            prefix_chars = prefix_chars.saturating_add(serialized_len);
                            prefix_has_entry = true;
                        }
                        prefix_idx += 1;
                        if prefix_has_entry && prefix_chars >= max_total_chars {
                            char_budget_exhausted = true;
                            cancelled.store(true, Ordering::Release);
                            break;
                        }
                    }
                    if char_budget_exhausted {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    time_budget_exhausted = true;
                    cancelled.store(true, Ordering::Release);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        // Drop the receiver before deciding whether to join: if we cancelled
        // early due to deadline or char budget exhaustion, do not block on any
        // single slow in-flight operation; otherwise all workers are finished.
        drop(receiver);
        if pending == 0 && !time_budget_exhausted && !char_budget_exhausted {
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    for op in &parsed {
        if let Some(slot) = slots.get_mut(op.index) {
            if slot.is_none() {
                let error = if char_budget_exhausted {
                    format!("max_total_chars budget exceeded ({max_total_chars} chars)")
                } else if time_budget_exhausted || cancelled.load(Ordering::Acquire) {
                    "cancelled: time_budget_ms exceeded".to_string()
                } else {
                    "time_budget_ms exceeded".to_string()
                };
                let entry = json!({
                    "id": op.id.clone(),
                    "tool": op.tool.clone().unwrap_or_default(),
                    "ok": false,
                    "error": error,
                });
                let len = serialized_char_len(&entry);
                *slot = Some((entry, len));
            }
        }
    }

    let mut results = Vec::with_capacity(slots.len());
    let mut used_chars = 0usize;
    let mut completed = 0usize;
    let mut truncated = false;

    for item in slots {
        let (entry, serialized_len) = item.unwrap_or_else(|| {
            let e = json!({
                "id": "?",
                "tool": "",
                "ok": false,
                "error": "internal batch error",
            });
            let l = serialized_char_len(&e);
            (e, l)
        });

        if used_chars.saturating_add(serialized_len) > max_total_chars && !results.is_empty() {
            truncated = true;
            results.push(json!({
                "id": entry.get("id").cloned().unwrap_or_else(|| Value::String("?".to_string())),
                "tool": entry.get("tool").cloned().unwrap_or_else(|| Value::String(String::new())),
                "ok": false,
                "error": format!("max_total_chars budget exceeded ({max_total_chars} chars)"),
            }));
            continue;
        }

        used_chars = used_chars.saturating_add(serialized_len);
        if entry.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            completed += 1;
        }
        results.push(entry);
    }

    Ok(json!({
        "results": results,
        "completed": completed,
        "total": results.len(),
        "truncated": truncated,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

fn parse_read_op(index: usize, raw: &Value) -> ReadOp {
    let Some(object) = raw.as_object() else {
        return ReadOp {
            index,
            id: index.to_string(),
            tool: None,
            args: None,
            error: Some("op must be an object".to_string()),
        };
    };

    let id = match object.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(Value::Null) | None => index.to_string(),
        Some(other) => other.to_string(),
    };

    let tool = match object.get("tool").and_then(Value::as_str) {
        Some(tool) if !tool.is_empty() => tool.to_string(),
        _ => {
            return ReadOp {
                index,
                id,
                tool: None,
                args: None,
                error: Some("tool name is required".to_string()),
            }
        }
    };

    if tool == "batch_read"
        || !matches!(
            tool.as_str(),
            "list_dir"
                | "read_file"
                | "git_status"
                | "git_diff"
                | "job_list"
                | "job_output"
                | "glob_find"
                | "grep_search"
                | "win_places"
                | "mesh_status"
                | "system_info"
                | "system_vitals"
                | "fs_index"
        )
    {
        let error = format!("tool '{tool}' is not allowed inside batch_read");
        return ReadOp {
            index,
            id,
            tool: Some(tool),
            args: None,
            error: Some(error),
        };
    }

    let mut op_args = match object.get("args") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => {
            return ReadOp {
                index,
                id,
                tool: Some(tool),
                args: None,
                error: Some("args must be an object".to_string()),
            }
        }
    };

    // `fs_index` is read-only inside a batch only for its status action: a
    // refresh or schedule would mutate the index, so reject it per operation.
    if tool == "fs_index" {
        let action = match op_args.get("action") {
            None | Some(Value::Null) => "status".to_string(),
            Some(Value::String(text)) => {
                let text = text.trim().to_ascii_lowercase();
                if text.is_empty() {
                    "status".to_string()
                } else {
                    text
                }
            }
            Some(_) => {
                return ReadOp {
                    index,
                    id,
                    tool: Some(tool),
                    args: None,
                    error: Some("fs_index action must be a string".to_string()),
                }
            }
        };
        if action != "status" {
            return ReadOp {
                index,
                id,
                tool: Some(tool),
                args: None,
                error: Some(format!(
                    "fs_index inside batch_read only supports action='status' (got '{action}'); \
call fs_index directly for '{action}'"
                )),
            };
        }
    }

    // A poll inside a batch must never block the other read operations.
    if tool == "job_output" {
        op_args["wait_ms"] = json!(0);
    }

    ReadOp {
        index,
        id,
        tool: Some(tool),
        args: Some(op_args),
        error: None,
    }
}

fn execute_read_op(policy: &NodePolicy, tool: &str, args: &Value) -> Result<Value, String> {
    // `batch_read` fans out to read-only tools; enforce the sandbox up front for
    // any operation that carries a caller path before dispatching.
    if let Some(raw) = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|raw| !raw.trim().is_empty())
    {
        policy.resolve_path_checked(raw.trim())?;
    }
    match tool {
        "list_dir" => list_dir(policy, args),
        "read_file" => read_file(policy, args),
        "git_status" => crate::git_tools::git_status(policy, args),
        "git_diff" => crate::git_tools::git_diff(policy, args),
        "job_list" => crate::shell_tools::job_list(args),
        "job_output" => {
            let mut op_args = args.clone();
            if let Some(object) = op_args.as_object_mut() {
                object.insert("wait_ms".to_string(), json!(0));
            }
            crate::shell_tools::job_output(&op_args)
        }
        "glob_find" => crate::fs_search::glob_find(policy, args),
        "grep_search" => crate::fs_search::grep_search(policy, args),
        "win_places" => crate::win_places::win_places(args),
        "mesh_status" => crate::node_tools::mesh_status_for_policy(policy, args),
        "system_info" => crate::node_tools::system_info(policy, args),
        "system_vitals" => crate::node_tools::system_vitals(policy, args),
        "fs_index" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|action| !action.is_empty())
                .unwrap_or("status")
                .to_ascii_lowercase();
            if action != "status" {
                return Err(format!(
                    "fs_index inside batch_read only supports action='status' (got '{action}'); \
call fs_index directly for '{action}'"
                ));
            }
            crate::fs_index::fs_index(policy, args)
        }
        other => Err(format!("tool '{other}' is not allowed inside batch_read")),
    }
}

fn read_result_entry(op: &ReadOp, result: Result<Value, String>) -> Value {
    let tool = op.tool.as_deref().unwrap_or_default();
    match result {
        Ok(data) => json!({
            "id": op.id.clone(),
            "tool": tool,
            "ok": true,
            "data": data,
        }),
        Err(error) => json!({
            "id": op.id.clone(),
            "tool": tool,
            "ok": false,
            "error": error,
        }),
    }
}

/// `batch_edit` MCP tool implementation.
pub fn batch_edit(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    if policy.read_only {
        return Err("server is in read-only mode".to_string());
    }

    let started = Instant::now();
    let ops = args
        .get("ops")
        .and_then(Value::as_array)
        .ok_or_else(|| "ops must be a non-empty list of edit/write operations".to_string())?;
    if ops.is_empty() {
        return Err("ops must be a non-empty list of edit/write operations".to_string());
    }
    if ops.len() > BATCH_EDIT_MAX_OPS {
        return Err(format!("ops exceeds maximum of {BATCH_EDIT_MAX_OPS} items"));
    }

    let stop_on_error = args
        .get("stop_on_error")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut results = Vec::with_capacity(ops.len());
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut stopped_early = false;

    for (index, item) in ops.iter().enumerate() {
        let id = operation_id(item, index);
        match execute_batch_edit_op(policy, item, dry_run) {
            Ok(data) => {
                completed += 1;
                results.push(json!({ "id": id, "ok": true, "data": data }));
            }
            Err(error) => {
                failed += 1;
                results.push(json!({ "id": id, "ok": false, "error": error }));
                if stop_on_error {
                    stopped_early = index + 1 < ops.len();
                    break;
                }
            }
        }
    }

    Ok(json!({
        "results": results,
        "completed": completed,
        "failed": failed,
        "total": ops.len(),
        "dry_run": dry_run,
        "stopped_early": stopped_early,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

fn execute_batch_edit_op(
    policy: &NodePolicy,
    item: &Value,
    dry_run: bool,
) -> Result<Value, String> {
    let object = item
        .as_object()
        .ok_or_else(|| "operation must be an object".to_string())?;

    let op_type = match object.get("op").and_then(Value::as_str).map(str::trim) {
        Some(op) if op.eq_ignore_ascii_case("write") => "write",
        Some(op) if op.eq_ignore_ascii_case("edit") => "edit",
        _ => return Err("op must be 'edit' or 'write'".to_string()),
    };

    // Enforce the sandbox for every batch operation before dispatch (the
    // individual write/edit helpers check again before touching disk).
    let raw_target = object
        .get("path")
        .and_then(Value::as_str)
        .filter(|raw| !raw.trim().is_empty());
    if let Some(raw) = raw_target {
        policy.resolve_path_checked(raw.trim())?;
    }

    if dry_run {
        return dry_run_op(policy, op_type, object);
    }

    let result = if op_type == "write" {
        write_file(policy, item)
    } else {
        edit_file(policy, item)
    };
    match result {
        Ok(value) => {
            // `write_file` / `edit_file` already invalidate, but keep the batch
            // path explicit so a future dispatcher change cannot leave stale
            // text cached.
            if let Some(raw) = raw_target {
                invalidate_file_cache(&policy.resolve_path(raw));
            }
            Ok(value)
        }
        Err(error) => Err(error),
    }
}

fn dry_run_op(
    policy: &NodePolicy,
    op_type: &str,
    object: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    let raw_path = match object.get("path").and_then(Value::as_str) {
        Some(path) if !path.trim().is_empty() => path,
        _ => return Err("path is required".to_string()),
    };

    let target = policy.resolve_path_checked(raw_path)?;
    policy.check_write(&target, Some(raw_path))?;

    if op_type == "write" {
        let content = object
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "content must be a string".to_string())?;
        return Ok(json!({
            "dry_run": true,
            "op": "write",
            "path": target.to_string_lossy(),
            "bytes": content.len(),
        }));
    }

    let old_string = match object.get("old_string").and_then(Value::as_str) {
        Some(old_string) if !old_string.is_empty() => old_string,
        _ => return Err("old_string must be a non-empty string".to_string()),
    };
    object
        .get("new_string")
        .and_then(Value::as_str)
        .ok_or_else(|| "new_string must be a string".to_string())?;

    if !target.is_file() {
        return Err(format!("File not found: {}", target.display()));
    }

    // Dry-run still has to read the file to validate matches, so apply the same
    // size ceiling as the real edit before `fs::read` loads it into RAM.
    let metadata = fs::metadata(&target).map_err(|error| format!("read failed: {error}"))?;
    if metadata.len() > MAX_EDIT_FILE_BYTES {
        return Err(format!(
            "edit_file failed: file size ({} bytes) exceeds {} byte limit; split the edit or use write_file for large files",
            metadata.len(),
            MAX_EDIT_FILE_BYTES
        ));
    }

    let raw = fs::read(&target).map_err(|error| format!("read failed: {error}"))?;
    if let Some(expected) = object
        .get("expected_sha256")
        .and_then(Value::as_str)
        .filter(|expected| !expected.is_empty())
    {
        let actual = sha256_hex(&raw);
        if expected.trim().to_ascii_lowercase() != actual {
            return Err(format!(
                "sha256 mismatch: expected {expected}, got {actual}"
            ));
        }
    }

    let occurrences = count_occurrences(&raw, old_string.as_bytes());
    if occurrences == 0 {
        return Err("old_string not found".to_string());
    }
    let replace_all = object
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if occurrences > 1 && !replace_all {
        return Err(format!("old_string is not unique ({occurrences} matches)"));
    }

    Ok(json!({
        "dry_run": true,
        "op": "edit",
        "path": target.to_string_lossy(),
        "matches": occurrences,
    }))
}

fn operation_id(item: &Value, index: usize) -> String {
    match item.get("id") {
        Some(Value::String(id)) => id.clone(),
        Some(Value::Null) | None => index.to_string(),
        Some(other) => other.to_string(),
    }
}

fn required_path(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key).and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => Ok(value.to_string()),
        _ => Err(format!("{key} is required")),
    }
}

fn clamp_i64(value: Option<&Value>, low: i64, high: i64, default: i64) -> i64 {
    value
        .and_then(Value::as_i64)
        .unwrap_or(default)
        .clamp(low, high)
}

fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() {
        return 0;
    }
    // `find_iter` yields non-overlapping matches, matching the edit semantics
    // (a replacement never re-scans the bytes it just inserted).
    memmem::find_iter(haystack, needle).count()
}

fn replace_first_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
    let index = find_subslice(haystack, needle)?;
    let mut output = Vec::with_capacity(haystack.len() + replacement.len());
    output.extend_from_slice(&haystack[..index]);
    output.extend_from_slice(replacement);
    output.extend_from_slice(&haystack[index + needle.len()..]);
    Some(output)
}

fn replace_all_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(relative) = find_subslice(&haystack[cursor..], needle) {
        let index = cursor + relative;
        output.extend_from_slice(&haystack[cursor..index]);
        output.extend_from_slice(replacement);
        cursor = index + needle.len();
    }
    output.extend_from_slice(&haystack[cursor..]);
    output
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    memmem::find(haystack, needle)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = format!(
                "rhm-core-{label}-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn policy(&self) -> NodePolicy {
            NodePolicy {
                workspace: self.path.clone(),
                ..NodePolicy::default()
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn path_string(path: &Path) -> String {
        path.to_string_lossy().to_string()
    }

    fn write_args(path: &Path, content: &str) -> Value {
        json!({ "path": path_string(path), "content": content })
    }

    fn edit_args(path: &Path, old_string: &str, new_string: &str) -> Value {
        json!({
            "path": path_string(path),
            "old_string": old_string,
            "new_string": new_string,
        })
    }

    fn cached_hits(path: &Path) -> Option<u64> {
        let key = file_cache_key(path)?;
        let cache = file_cache_guard();
        cache.entries.get(&key).map(|entry| entry.hits)
    }

    /// Insert an entry as if a previous read had cached `path`, to prove the
    /// policy guards run before the cache is consulted.
    fn seed_cache_entry(path: &Path) -> String {
        let metadata = fs::metadata(path).expect("metadata for seeded cache entry");
        let modified = metadata.modified().expect("mtime for seeded cache entry");
        let content: Arc<str> = Arc::from(fs::read_to_string(path).expect("read seeded file"));
        let key = file_cache_key(path).expect("canonical key for seeded cache entry");
        file_cache_guard()
            .insert(key, content, metadata.len(), modified)
            .to_string()
    }

    fn with_index_db<T>(db: &Path, run: impl FnOnce() -> T) -> T {
        let _guard = crate::fs_index::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(crate::fs_index::FS_INDEX_DB_ENV);
        std::env::set_var(crate::fs_index::FS_INDEX_DB_ENV, db);
        let outcome = run();
        match previous {
            Some(value) => std::env::set_var(crate::fs_index::FS_INDEX_DB_ENV, value),
            None => std::env::remove_var(crate::fs_index::FS_INDEX_DB_ENV),
        }
        outcome
    }

    fn batch_read_git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn write_file_is_atomic_and_creates_directories() {
        let dir = TestDir::new("write");
        let policy = dir.policy();
        let target = dir.path().join("nested/deeper/hello.txt");

        let result = write_file(&policy, &write_args(&target, "hello world")).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["bytes"], 11);
        assert_eq!(result["sha256"], sha256_hex(b"hello world"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello world");

        let leftovers: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".rhm-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");

        let result = write_file(&policy, &write_args(&target, "replacement")).unwrap();
        assert_eq!(result["bytes"], 11);
        assert_eq!(fs::read_to_string(&target).unwrap(), "replacement");
    }

    #[test]
    fn write_file_honours_create_dirs_false() {
        let dir = TestDir::new("no-dirs");
        let policy = dir.policy();
        let target = dir.path().join("missing/file.txt");
        let args = json!({
            "path": path_string(&target),
            "content": "data",
            "create_dirs": false,
        });

        let error = write_file(&policy, &args).unwrap_err();
        assert!(error.contains("parent directory does not exist"));
        assert!(!target.exists());
    }

    #[test]
    fn list_dir_and_read_file_return_raw_structured_json() {
        let dir = TestDir::new("raw-json");
        let policy = dir.policy();
        let target = dir.path().join("alpha.txt");
        fs::write(&target, "alpha\nbeta\n").unwrap();

        let listing = list_dir(&policy, &json!({ "path": path_string(dir.path()) })).unwrap();
        let entries = listing["entries"].as_array().unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.as_str() == Some("alpha.txt")));
        assert_eq!(listing["count"], 1);
        assert!(listing["content"].is_string());
        assert!(listing["content"].as_array().is_none());

        let file = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        let file_content = file["content"].as_str().unwrap();
        assert!(file_content.contains("   1 | alpha"));
        assert!(file_content.contains("   2 | beta"));
        assert_eq!(file_content.lines().count(), 2);
        assert!(file["lines"].is_null());
        assert_eq!(file["start_line"], 1);
        assert_eq!(file["end_line"], 2);
        assert_eq!(file["total_lines"], 2);
        assert!(file["content"].as_array().is_none());

        let err =
            read_file_with_limit(&policy, &json!({ "path": path_string(&target) }), 4).unwrap_err();
        assert!(err.contains("exceeds 4 byte limit"), "got: {err}");
    }

    #[test]
    fn list_dir_without_path_checks_the_workspace_for_sensitive_targets() {
        let dir = TestDir::new("list-dir-default");
        let policy = dir.policy();
        fs::write(dir.path().join("only.txt"), "data").unwrap();

        let listing = list_dir(&policy, &json!({})).unwrap();
        assert_eq!(listing["path"], path_string(dir.path()));
        assert_eq!(listing["entries"], json!(["only.txt"]));

        // A policy workspace that points into a protected directory must be
        // refused even when the caller omits `path` entirely.
        let sensitive_workspace = dir.path().join("RemoteHarnessMCP");
        fs::create_dir_all(&sensitive_workspace).unwrap();
        let sensitive_policy = NodePolicy {
            workspace: sensitive_workspace,
            ..NodePolicy::default()
        };
        let error = list_dir(&sensitive_policy, &json!({})).unwrap_err();
        assert!(
            error.contains("sensitive path"),
            "expected the default workspace guard to reject sensitive targets: {error}"
        );
    }

    #[test]
    fn read_file_past_eof_returns_empty_content_with_an_ordered_range() {
        let dir = TestDir::new("read-past-eof");
        let policy = dir.policy();
        let target = dir.path().join("short.txt");
        fs::write(&target, "one\ntwo\nthree\n").unwrap();

        let result = read_file(
            &policy,
            &json!({ "path": path_string(&target), "start_line": 10 }),
        )
        .unwrap();
        assert_eq!(result["content"], "");
        assert_eq!(result["start_line"], 10);
        assert_eq!(result["end_line"], 10);
        assert_eq!(result["total_lines"], 3);

        // An end before the start is normalized to an empty, non-inverted range
        // instead of reporting `start_line: 2, end_line: 1`.
        let result = read_file(
            &policy,
            &json!({
                "path": path_string(&target),
                "start_line": 2,
                "end_line": 1
            }),
        )
        .unwrap();
        assert_eq!(result["content"], "");
        assert_eq!(result["start_line"], 2);
        assert_eq!(result["end_line"], 2);
        assert_eq!(result["total_lines"], 3);
    }

    #[test]
    fn read_file_reuses_cached_content_for_paginated_reads() {
        let dir = TestDir::new("cache-hit");
        let policy = dir.policy();
        let target = dir.path().join("paged.txt");
        fs::write(&target, "alpha\nbeta\ngamma\n").unwrap();

        let first = read_file(
            &policy,
            &json!({
                "path": path_string(&target),
                "start_line": 1,
                "end_line": 1
            }),
        )
        .unwrap();
        assert!(first["content"].as_str().unwrap().contains("alpha"));
        assert_eq!(cached_hits(&target), Some(0));

        // The next page must reuse the cached text rather than re-reading disk.
        let second = read_file(
            &policy,
            &json!({
                "path": path_string(&target),
                "start_line": 2,
                "end_line": 2
            }),
        )
        .unwrap();
        assert!(second["content"].as_str().unwrap().contains("beta"));
        assert_eq!(cached_hits(&target), Some(1));

        let third = read_file(
            &policy,
            &json!({
                "path": path_string(&target),
                "start_line": 3,
                "end_line": 3
            }),
        )
        .unwrap();
        assert!(third["content"].as_str().unwrap().contains("gamma"));
        assert_eq!(cached_hits(&target), Some(2));
    }

    #[test]
    fn read_file_revalidates_cached_content_against_size_and_mtime() {
        let dir = TestDir::new("cache-revalidate");
        let policy = dir.policy();
        let target = dir.path().join("changing.txt");
        fs::write(&target, "alpha\n").unwrap();

        let first = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert!(first["content"].as_str().unwrap().contains("alpha"));
        assert_eq!(cached_hits(&target), Some(0));

        // Same-size content change: the mtime fingerprint must notice it.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&target, "bravo\n").unwrap();
        let file = OpenOptions::new().write(true).open(&target).unwrap();
        let times = fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(5));
        let _ = file.set_times(times);
        drop(file);

        let second = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        let second_content = second["content"].as_str().unwrap();
        assert!(second_content.contains("bravo"), "got: {second_content}");
        assert!(!second_content.contains("alpha"), "got: {second_content}");
        assert_eq!(cached_hits(&target), Some(0));

        // A size change must invalidate even when the mtime is unchanged.
        fs::write(&target, "charlie\ndelta\n").unwrap();
        let third = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        let third_content = third["content"].as_str().unwrap();
        assert!(third_content.contains("delta"), "got: {third_content}");
        assert!(!third_content.contains("bravo"), "got: {third_content}");
        assert_eq!(cached_hits(&target), Some(0));
    }

    #[test]
    fn write_file_and_edit_file_invalidate_cached_content() {
        let dir = TestDir::new("cache-invalidate");
        let policy = dir.policy();
        let target = dir.path().join("mutated.txt");
        fs::write(&target, "one\n").unwrap();

        let first = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert!(first["content"].as_str().unwrap().contains("one"));
        assert_eq!(cached_hits(&target), Some(0));

        write_file(&policy, &write_args(&target, "two\n")).unwrap();
        assert_eq!(cached_hits(&target), None);
        let after_write = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert!(after_write["content"].as_str().unwrap().contains("two"));
        assert_eq!(cached_hits(&target), Some(0));

        edit_file(&policy, &edit_args(&target, "two", "three")).unwrap();
        assert_eq!(cached_hits(&target), None);
        let after_edit = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert!(after_edit["content"].as_str().unwrap().contains("three"));
        assert_eq!(cached_hits(&target), Some(0));
    }

    #[test]
    fn batch_edit_invalidation_drops_cached_content_after_a_real_edit() {
        let dir = TestDir::new("cache-batch-invalidate");
        let policy = dir.policy();
        let target = dir.path().join("batched.txt");
        fs::write(&target, "before\n").unwrap();

        read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert_eq!(cached_hits(&target), Some(0));

        let result = batch_edit(
            &policy,
            &json!({
                "ops": [{
                    "id": "write",
                    "op": "write",
                    "path": path_string(&target),
                    "content": "after\n"
                }]
            }),
        )
        .unwrap();
        assert_eq!(result["completed"], 1);
        assert_eq!(cached_hits(&target), None);

        let read = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        assert!(read["content"].as_str().unwrap().contains("after"));
        assert_eq!(cached_hits(&target), Some(0));
    }

    #[test]
    fn sensitive_paths_are_rejected_before_the_content_cache_is_consulted() {
        let dir = TestDir::new("cache-security");
        let policy = dir.policy();
        let sensitive_dir = dir.path().join("RemoteHarnessMCP");
        fs::create_dir_all(&sensitive_dir).unwrap();
        let secret = sensitive_dir.join("token.json");
        fs::write(&secret, "top-secret\n").unwrap();

        // Seed the cache as if an earlier read had cached the sensitive target.
        let seeded_etag = seed_cache_entry(&secret);
        assert_eq!(cached_hits(&secret), Some(0));

        let error = read_file(&policy, &json!({ "path": path_string(&secret) })).unwrap_err();
        assert!(error.contains("sensitive path"), "got: {error}");
        // SEC-05 must run first: a cache lookup would have incremented `hits`.
        assert_eq!(cached_hits(&secret), Some(0));

        // Even when a matching `if_none_match` ETag is supplied, SEC-05 must
        // reject sensitive paths before consulting the cache or returning 304.
        let error = read_file(
            &policy,
            &json!({ "path": path_string(&secret), "if_none_match": seeded_etag }),
        )
        .unwrap_err();
        assert!(error.contains("sensitive path"), "got: {error}");
        assert_eq!(cached_hits(&secret), Some(0));
    }

    #[test]
    fn read_file_returns_etag_and_honors_if_none_match() {
        let dir = TestDir::new("read-etag");
        let policy = dir.policy();
        let target = dir.path().join("etag.txt");
        fs::write(&target, "alpha\nbeta\n").unwrap();

        let first = read_file(&policy, &json!({ "path": path_string(&target) })).unwrap();
        let etag = first["etag"]
            .as_str()
            .expect("read_file must include etag")
            .to_string();
        assert!(etag.starts_with("sha256:"), "unexpected etag: {etag}");
        assert!(
            etag.ends_with("-11"),
            "unexpected etag length suffix: {etag}"
        );
        assert!(first["not_modified"].is_null());
        assert!(first["content"].as_str().unwrap().contains("alpha"));
        assert_eq!(cached_hits(&target), Some(0));

        // Matching `if_none_match` reuses the cached ETag and omits content.
        let not_modified = read_file(
            &policy,
            &json!({ "path": path_string(&target), "if_none_match": etag }),
        )
        .unwrap();
        assert_eq!(not_modified["path"], path_string(&target));
        assert_eq!(not_modified["etag"], etag);
        assert_eq!(not_modified["not_modified"], true);
        assert_eq!(not_modified["bytes"], 11);
        assert!(not_modified.get("content").is_none());
        assert_eq!(cached_hits(&target), Some(1));

        // Mismatched `if_none_match` returns the full rendered content.
        let mismatched = read_file(
            &policy,
            &json!({
                "path": path_string(&target),
                "if_none_match": "sha256:0000000000000000-0"
            }),
        )
        .unwrap();
        assert!(mismatched["not_modified"].is_null());
        assert!(mismatched["content"].as_str().unwrap().contains("beta"));
        assert_eq!(mismatched["etag"], etag);

        // When the file changes, the old ETag no longer matches and full
        // content is returned with a new ETag.
        write_file(&policy, &write_args(&target, "alpha\ngamma updated\n")).unwrap();
        let updated = read_file(
            &policy,
            &json!({ "path": path_string(&target), "if_none_match": etag }),
        )
        .unwrap();
        assert!(updated["not_modified"].is_null());
        assert!(updated["content"]
            .as_str()
            .unwrap()
            .contains("gamma updated"));
        let new_etag = updated["etag"].as_str().unwrap().to_string();
        assert_ne!(new_etag, etag);
        assert!(new_etag.ends_with("-20"), "got: {new_etag}");

        let second_not_modified = read_file(
            &policy,
            &json!({ "path": path_string(&target), "if_none_match": new_etag }),
        )
        .unwrap();
        assert_eq!(second_not_modified["not_modified"], true);
        assert_eq!(second_not_modified["etag"], new_etag);
        assert_eq!(second_not_modified["bytes"], 20);
        assert!(second_not_modified.get("content").is_none());
    }

    #[test]
    fn write_file_rejects_an_invalid_mode() {
        let dir = TestDir::new("invalid-mode");
        let policy = dir.policy();
        let target = dir.path().join("invalid.txt");
        let mut args = write_args(&target, "data");
        args["mode"] = json!(true);

        let error = write_file(&policy, &args).unwrap_err();
        assert!(error.contains("invalid mode"));
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_applies_octal_and_integer_modes_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("write-mode-unix");
        let policy = dir.policy();
        let target = dir.path().join("script.sh");

        let mut args = write_args(&target, "#!/bin/sh\n");
        args["mode"] = json!("0755");
        let result = write_file(&policy, &args).unwrap();
        assert_eq!(result["mode_applied"], true);
        assert_eq!(result["mode"], "0755");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let mut args = write_args(&target, "data\n");
        args["mode"] = json!(0o640);
        let result = write_file(&policy, &args).unwrap();
        assert_eq!(result["mode_applied"], true);
        assert_eq!(result["mode"], "0640");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let mut args = write_args(&target, "plain\n");
        args["mode"] = json!("644");
        let result = write_file(&policy, &args).unwrap();
        assert_eq!(result["mode_applied"], true);
        assert_eq!(result["mode"], "0644");
    }

    #[cfg(windows)]
    #[test]
    fn write_file_reports_mode_not_applied_on_windows() {
        let dir = TestDir::new("write-mode-windows");
        let policy = dir.policy();
        let target = dir.path().join("script.sh");

        let mut args = write_args(&target, "#!/bin/sh\n");
        args["mode"] = json!("0755");
        let result = write_file(&policy, &args).unwrap();
        assert_eq!(result["mode_applied"], false);
        assert!(result["mode"].as_str().is_some());
        let note = result["mode_note"].as_str().unwrap();
        assert!(note.contains("execute bit"));
    }

    #[test]
    fn edit_file_replaces_a_single_occurrence() {
        let dir = TestDir::new("edit-single");
        let policy = dir.policy();
        let target = dir.path().join("single.txt");
        fs::write(&target, "alpha beta gamma").unwrap();

        let result = edit_file(&policy, &edit_args(&target, "beta", "BETA")).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["replacements"], 1);
        assert_eq!(result["sha256"], sha256_hex(b"alpha BETA gamma"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "alpha BETA gamma");
    }

    #[test]
    fn edit_file_checks_expected_sha256_and_replace_all() {
        let dir = TestDir::new("edit-all");
        let policy = dir.policy();
        let target = dir.path().join("all.txt");
        fs::write(&target, "foo foo bar").unwrap();
        let original_sha = sha256_hex(b"foo foo bar");

        let mut mismatch = edit_args(&target, "foo", "baz");
        mismatch["expected_sha256"] = json!("deadbeef");
        let error = edit_file(&policy, &mismatch).unwrap_err();
        assert!(error.contains("sha256 mismatch"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "foo foo bar");

        let error = edit_file(&policy, &edit_args(&target, "foo", "baz")).unwrap_err();
        assert!(error.contains("not unique"));

        let mut replace_all = edit_args(&target, "foo", "baz");
        replace_all["replace_all"] = json!(true);
        replace_all["expected_sha256"] = json!(original_sha);
        let result = edit_file(&policy, &replace_all).unwrap();
        assert_eq!(result["replacements"], 2);
        assert_eq!(result["sha256"], sha256_hex(b"baz baz bar"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "baz baz bar");
    }

    #[test]
    fn edit_file_rejects_files_over_max_edit_file_bytes() {
        let dir = TestDir::new("edit-too-large");
        let policy = dir.policy();
        let target = dir.path().join("large.txt");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&target)
            .unwrap();
        file.set_len(MAX_EDIT_FILE_BYTES + 1).unwrap();
        drop(file);

        let error = edit_file(&policy, &edit_args(&target, "a", "b")).unwrap_err();
        assert!(error.contains("exceeds"), "got: {error}");
        assert!(
            error.contains(&MAX_EDIT_FILE_BYTES.to_string()),
            "got: {error}"
        );
        // The oversized file must be left untouched (metadata check happened
        // before any read or temporary-file write).
        assert_eq!(
            fs::metadata(&target).unwrap().len(),
            MAX_EDIT_FILE_BYTES + 1
        );
    }

    #[test]
    fn edit_file_uses_memmem_for_single_and_multiple_matches() {
        let dir = TestDir::new("edit-memmem");
        let policy = dir.policy();
        let target = dir.path().join("memmem.txt");
        fs::write(&target, "zero needle one needle two").unwrap();

        let result = edit_file(&policy, &edit_args(&target, "zero", "ZERO")).unwrap();
        assert_eq!(result["replacements"], 1);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "ZERO needle one needle two"
        );

        let error = edit_file(&policy, &edit_args(&target, "needle", "NEEDLE")).unwrap_err();
        assert!(error.contains("not unique"), "got: {error}");

        let mut replace_all = edit_args(&target, "needle", "NEEDLE");
        replace_all["replace_all"] = json!(true);
        let result = edit_file(&policy, &replace_all).unwrap();
        assert_eq!(result["replacements"], 2);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "ZERO NEEDLE one NEEDLE two"
        );
    }

    #[test]
    fn memmem_backed_helpers_match_single_and_multiple_occurrences() {
        assert_eq!(count_occurrences(b"one needle two needle", b"needle"), 2);
        assert_eq!(count_occurrences(b"aaaa", b"aa"), 2);
        assert_eq!(count_occurrences(b"short", b"needle"), 0);
        assert_eq!(count_occurrences(b"anything", b""), 0);

        assert_eq!(find_subslice(b"prefix needle suffix", b"needle"), Some(7));
        assert_eq!(find_subslice(b"needle at start", b"needle"), Some(0));
        assert_eq!(find_subslice(b"absent", b"needle"), None);
        assert_eq!(find_subslice(b"anything", b""), None);
    }

    #[test]
    fn edit_file_reports_missing_needle_and_missing_file() {
        let dir = TestDir::new("edit-missing");
        let policy = dir.policy();
        let target = dir.path().join("missing.txt");

        let error = edit_file(&policy, &edit_args(&target, "a", "b")).unwrap_err();
        assert!(error.contains("File not found"));

        fs::write(&target, "alpha").unwrap();
        let error = edit_file(&policy, &edit_args(&target, "zzz", "b")).unwrap_err();
        assert!(error.contains("old_string not found"));
    }

    #[test]
    fn protected_git_paths_cannot_be_written_or_edited() {
        let dir = TestDir::new("git-guard");
        let policy = dir.policy();
        let hook = dir.path().join(".git/hooks/pre-commit");
        let config = dir.path().join(".git/config");

        let error = write_file(&policy, &write_args(&hook, "#!/bin/sh\n")).unwrap_err();
        assert!(error.contains("protected git path"));
        assert!(!hook.exists());

        let error = write_file(&policy, &write_args(&config, "[core]\n")).unwrap_err();
        assert!(error.contains("protected git path"));

        fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
        fs::write(&config, "[core]\n").unwrap();
        let error = edit_file(&policy, &edit_args(&config, "[core]", "[other]")).unwrap_err();
        assert!(error.contains("protected git path"));
        assert_eq!(fs::read_to_string(&config).unwrap(), "[core]\n");
    }

    #[test]
    fn protected_git_checks_are_case_insensitive_and_cover_nested_repos() {
        let dir = TestDir::new("git-case");
        let policy = dir.policy();
        let candidates = [
            dir.path().join(".GIT/Hooks/pre-commit"),
            dir.path().join(".Git/Config"),
            dir.path().join("nested/.git/hooks/pre-commit"),
        ];

        for candidate in candidates {
            let error = write_file(&policy, &write_args(&candidate, "blocked")).unwrap_err();
            assert!(
                error.contains("protected git path"),
                "expected protection for {}: {error}",
                candidate.display()
            );
        }
    }

    #[test]
    fn read_only_blocks_mutations_but_allows_batch_reads() {
        let dir = TestDir::new("read-only");
        let mut policy = dir.policy();
        policy.read_only = true;
        let target = dir.path().join("blocked.txt");

        let error = write_file(&policy, &write_args(&target, "nope")).unwrap_err();
        assert!(error.contains("read-only"));

        let error = edit_file(&policy, &edit_args(&target, "a", "b")).unwrap_err();
        assert!(error.contains("read-only"));

        let dry_run = json!({
            "dry_run": true,
            "ops": [
                { "id": "w", "op": "write", "path": path_string(&target), "content": "nope" }
            ]
        });
        let error = batch_edit(&policy, &dry_run).unwrap_err();
        assert!(error.contains("read-only"));

        let result = batch_read(
            &policy,
            &json!({ "ops": [{ "id": "ls", "tool": "list_dir", "args": {} }] }),
        )
        .unwrap();
        assert_eq!(result["completed"], 1);
    }

    #[test]
    fn write_roots_are_enforced_for_writes_and_edits() {
        let dir = TestDir::new("write-roots");
        let allowed = dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();
        let policy = NodePolicy {
            workspace: dir.path().to_path_buf(),
            write_roots: vec![allowed.clone()],
            ..NodePolicy::default()
        };

        let inside = allowed.join("inside.txt");
        assert!(write_file(&policy, &write_args(&inside, "one")).is_ok());
        assert!(edit_file(&policy, &edit_args(&inside, "one", "two")).is_ok());
        assert_eq!(fs::read_to_string(&inside).unwrap(), "two");

        let outside = dir.path().join("outside.txt");
        let error = write_file(&policy, &write_args(&outside, "nope")).unwrap_err();
        assert!(error.contains("outside allowed write roots"));
        assert!(!outside.exists());

        fs::write(&outside, "outside").unwrap();
        let error = edit_file(&policy, &edit_args(&outside, "outside", "nope")).unwrap_err();
        assert!(error.contains("outside allowed write roots"));

        let traversal = allowed.join("..").join("escaped.txt");
        let error = write_file(&policy, &write_args(&traversal, "nope")).unwrap_err();
        assert!(error.contains("outside allowed write roots"));
    }

    #[test]
    fn empty_write_roots_allow_any_path() {
        let dir = TestDir::new("no-write-roots");
        let policy = dir.policy();
        let target = dir.path().join("anywhere.txt");
        assert!(write_file(&policy, &write_args(&target, "ok")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn write_roots_do_not_follow_symlinks_outside_the_root() {
        use std::os::unix::fs::symlink;

        let dir = TestDir::new("write-roots-symlink");
        let allowed = dir.path().join("allowed");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, allowed.join("escape")).unwrap();

        let policy = NodePolicy {
            workspace: dir.path().to_path_buf(),
            write_roots: vec![allowed.clone()],
            ..NodePolicy::default()
        };
        let target = allowed.join("escape/escaped.txt");
        let error = write_file(&policy, &write_args(&target, "nope")).unwrap_err();
        assert!(error.contains("outside allowed write roots"));
        assert!(!outside.join("escaped.txt").exists());
    }

    #[test]
    fn batch_read_runs_list_and_read_operations() {
        let dir = TestDir::new("batch-read");
        let policy = dir.policy();
        let target = dir.path().join("alpha.txt");
        fs::write(&target, "alpha\nbeta\n").unwrap();

        let result = batch_read(
            &policy,
            &json!({
                "ops": [
                    { "id": "list", "tool": "list_dir", "args": { "path": path_string(dir.path()) } },
                    { "id": "read", "tool": "read_file", "args": { "path": path_string(&target) } }
                ],
                "time_budget_ms": 5000,
                "max_total_chars": 200_000
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 2);
        assert_eq!(result["total"], 2);
        assert_eq!(result["truncated"], false);

        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["id"], "list");
        assert_eq!(results[0]["ok"], true);
        let entries = results[0]["data"]["entries"].as_array().unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.as_str() == Some("alpha.txt")));
        let content = results[0]["data"]["content"].as_str().unwrap();
        assert!(content.contains("alpha.txt"));

        assert_eq!(results[1]["id"], "read");
        assert_eq!(results[1]["ok"], true);
        let content = results[1]["data"]["content"].as_str().unwrap();
        assert!(content.contains("alpha"));
    }

    #[test]
    fn batch_read_runs_wave_two_read_only_tools_and_restricts_fs_index() {
        let dir = TestDir::new("batch-read-wave2");
        let policy = dir.policy();
        fs::write(dir.path().join("alpha.rs"), "needle\n").unwrap();
        fs::write(dir.path().join("beta.txt"), "other\n").unwrap();
        let db = dir.path().join("batch-index.db");

        let result = with_index_db(&db, || {
            batch_read(
                &policy,
                &json!({
                    "ops": [
                        {
                            "id": "glob",
                            "tool": "glob_find",
                            "args": {
                                "pattern": "*.rs",
                                "path": path_string(dir.path()),
                                "use_index": "off"
                            }
                        },
                        {
                            "id": "grep",
                            "tool": "grep_search",
                            "args": {
                                "pattern": "needle",
                                "path": path_string(dir.path()),
                                "format": "json"
                            }
                        },
                        {
                            "id": "index",
                            "tool": "fs_index",
                            "args": { "action": "status" }
                        },
                        {
                            "id": "refresh",
                            "tool": "fs_index",
                            "args": { "action": "refresh" }
                        }
                    ],
                    "time_budget_ms": 10_000,
                    "max_total_chars": 200_000
                }),
            )
            .unwrap()
        });

        assert_eq!(result["total"], 4);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);

        assert_eq!(results[0]["id"], "glob");
        assert_eq!(results[0]["ok"], true);
        let files = results[0]["data"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].as_str().unwrap().ends_with("alpha.rs"));

        assert_eq!(results[1]["id"], "grep");
        assert_eq!(results[1]["ok"], true);
        assert_eq!(results[1]["data"]["count"], 1);

        assert_eq!(results[2]["id"], "index");
        assert_eq!(results[2]["ok"], true);
        assert_eq!(results[2]["data"]["action"], "status");

        assert_eq!(results[3]["id"], "refresh");
        assert_eq!(results[3]["ok"], false);
        let error = results[3]["error"].as_str().unwrap();
        assert!(error.contains("only supports action='status'"));
        assert!(error.contains("refresh"));
    }

    #[test]
    fn batch_read_runs_git_status_and_job_list() {
        let dir = TestDir::new("batch-read-git-jobs");
        let mut policy = dir.policy();
        policy.read_only = true;
        policy.allow_shell = false;

        let result = batch_read(
            &policy,
            &json!({
                "ops": [
                    {
                        "id": "status",
                        "tool": "git_status",
                        "args": { "path": path_string(dir.path()) }
                    },
                    { "id": "jobs", "tool": "job_list", "args": { "limit": 1 } }
                ],
                "time_budget_ms": 18_000,
                "max_total_chars": 200_000
            }),
        )
        .unwrap();

        assert_eq!(result["total"], 2);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["id"], "status");
        assert_eq!(results[1]["id"], "jobs");

        if batch_read_git_available() {
            assert_eq!(results[0]["ok"], true);
        } else {
            assert_eq!(results[0]["ok"], false);
            assert!(results[0]["error"]
                .as_str()
                .unwrap()
                .contains("git is not installed"));
        }

        assert_eq!(results[1]["ok"], true);
        assert!(results[1]["data"]["jobs"].is_array());
    }

    #[test]
    fn batch_read_forces_job_output_to_poll_without_waiting() {
        let op = parse_read_op(
            0,
            &json!({
                "id": "poll",
                "tool": "job_output",
                "args": { "job_id": "job-1", "wait_ms": 20_000 }
            }),
        );

        assert!(op.error.is_none());
        assert_eq!(op.args.unwrap()["wait_ms"], 0);
    }

    #[test]
    fn batch_read_rejects_disallowed_tools_per_operation() {
        let dir = TestDir::new("batch-read-denied");
        let policy = dir.policy();

        let result = batch_read(
            &policy,
            &json!({
                "ops": [
                    { "id": "write", "tool": "write_file", "args": {} },
                    { "tool": "batch_read", "args": {} },
                    "not-an-object"
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 0);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["ok"], false);
        assert!(results[0]["error"]
            .as_str()
            .unwrap()
            .contains("not allowed inside batch_read"));
        assert_eq!(results[1]["ok"], false);
        assert_eq!(results[2]["id"], "2");
        assert!(results[2]["error"]
            .as_str()
            .unwrap()
            .contains("op must be an object"));
    }

    #[test]
    fn batch_read_rejects_more_than_sixteen_operations() {
        let dir = TestDir::new("batch-read-limit");
        let policy = dir.policy();
        let ops: Vec<Value> = (0..17).map(|_| json!({ "tool": "list_dir" })).collect();
        let error = batch_read(&policy, &json!({ "ops": ops })).unwrap_err();
        assert!(error.contains("maximum of 16"));
    }

    #[test]
    fn batch_read_enforces_total_character_budget() {
        let dir = TestDir::new("batch-read-budget");
        let policy = dir.policy();
        let target = dir.path().join("large.txt");
        fs::write(&target, "x".repeat(5_000)).unwrap();

        let result = batch_read(
            &policy,
            &json!({
                "ops": [
                    { "id": "one", "tool": "read_file", "args": { "path": path_string(&target) } },
                    { "id": "two", "tool": "read_file", "args": { "path": path_string(&target) } }
                ],
                "max_total_chars": 1_000
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 1);
        assert_eq!(result["total"], 2);
        assert_eq!(result["truncated"], true);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["ok"], false);
        assert!(results[1]["error"]
            .as_str()
            .unwrap()
            .contains("max_total_chars budget exceeded"));
    }

    #[test]
    fn batch_read_clamps_budgets() {
        assert_eq!(
            clamp_i64(Some(&json!(1)), 100, BATCH_READ_MAX_BUDGET_MS, 18_000),
            100
        );
        assert_eq!(
            clamp_i64(
                Some(&json!(1_000_000)),
                100,
                BATCH_READ_MAX_BUDGET_MS,
                18_000
            ),
            BATCH_READ_MAX_BUDGET_MS
        );
        assert_eq!(
            clamp_i64(None, 100, BATCH_READ_MAX_BUDGET_MS, 18_000),
            18_000
        );
    }

    #[test]
    fn batch_read_uses_bounded_worker_pool_and_preserves_order() {
        let dir = TestDir::new("batch-read-pool");
        let policy = dir.policy();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let active_exec = Arc::clone(&active);
        let max_active_exec = Arc::clone(&max_active);

        let ops: Vec<Value> = (0..12)
            .map(|idx| {
                // Earlier ops sleep longer so completion happens out of order.
                let delay_ms = if idx < 3 { 40 } else { 5 };
                json!({
                    "id": format!("op-{idx}"),
                    "tool": "list_dir",
                    "args": { "idx": idx, "delay_ms": delay_ms }
                })
            })
            .collect();

        let result = batch_read_with_executor(
            &policy,
            &json!({ "ops": ops, "concurrency": 3, "time_budget_ms": 10_000 }),
            move |_policy, _tool, op_args| {
                let current = active_exec.fetch_add(1, Ordering::SeqCst) + 1;
                max_active_exec.fetch_max(current, Ordering::SeqCst);
                let delay_ms = op_args.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
                if delay_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_ms));
                }
                active_exec.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({ "idx": op_args["idx"] }))
            },
        )
        .unwrap();

        assert_eq!(result["completed"], 12);
        assert_eq!(result["total"], 12);
        let peak = max_active.load(Ordering::SeqCst);
        assert!(peak <= 3, "expected bounded concurrency <= 3, got {peak}");
        assert!(peak >= 2, "expected concurrent execution >= 2, got {peak}");

        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 12);
        for (idx, entry) in results.iter().enumerate() {
            assert_eq!(entry["id"], format!("op-{idx}"));
            assert_eq!(entry["ok"], true);
            assert_eq!(entry["data"]["idx"], idx);
        }
    }

    #[test]
    fn batch_read_caps_concurrency_at_eight_workers() {
        let dir = TestDir::new("batch-read-cap8");
        let policy = dir.policy();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let active_exec = Arc::clone(&active);
        let max_active_exec = Arc::clone(&max_active);

        let ops: Vec<Value> = (0..16)
            .map(|idx| json!({ "id": format!("op-{idx}"), "tool": "list_dir", "args": { "idx": idx } }))
            .collect();

        let result = batch_read_with_executor(
            &policy,
            &json!({ "ops": ops, "concurrency": 64, "time_budget_ms": 10_000 }),
            move |_policy, _tool, op_args| {
                let current = active_exec.fetch_add(1, Ordering::SeqCst) + 1;
                max_active_exec.fetch_max(current, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(20));
                active_exec.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({ "idx": op_args["idx"] }))
            },
        )
        .unwrap();

        assert_eq!(result["completed"], 16);
        let peak = max_active.load(Ordering::SeqCst);
        assert!(
            peak <= BATCH_READ_MAX_WORKERS,
            "expected concurrency cap <= {BATCH_READ_MAX_WORKERS}, got {peak}"
        );
    }

    #[test]
    fn batch_read_cancels_queued_ops_when_time_budget_expires() {
        let dir = TestDir::new("batch-read-cancel-timeout");
        let policy = dir.policy();
        let started = Arc::new(AtomicUsize::new(0));
        let started_exec = Arc::clone(&started);

        let ops: Vec<Value> = (0..12)
            .map(|idx| json!({ "id": format!("op-{idx}"), "tool": "list_dir", "args": {} }))
            .collect();

        let result = batch_read_with_executor(
            &policy,
            &json!({ "ops": ops, "concurrency": 2, "time_budget_ms": 100 }),
            move |_policy, _tool, _op_args| {
                started_exec.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(220));
                Ok(json!({ "done": true }))
            },
        )
        .unwrap();

        assert_eq!(result["total"], 12);
        assert_eq!(result["completed"], 0);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 12);
        for (idx, entry) in results.iter().enumerate() {
            assert_eq!(entry["id"], format!("op-{idx}"));
            assert_eq!(entry["ok"], false);
            let error = entry["error"].as_str().unwrap();
            assert!(
                error.contains("time_budget_ms exceeded"),
                "unexpected error for {idx}: {error}"
            );
        }

        // Only the 2 worker slots could start before the 100ms deadline; wait
        // past their sleep to verify workers exited without running queued ops.
        thread::sleep(Duration::from_millis(260));
        let total_started = started.load(Ordering::SeqCst);
        assert!(
            total_started <= 2,
            "expected cooperative cancellation to skip queued ops, but {total_started} started"
        );
    }

    #[test]
    fn batch_read_cancels_queued_ops_when_char_budget_exhausted() {
        let dir = TestDir::new("batch-read-cancel-chars");
        let policy = dir.policy();
        let executed = Arc::new(AtomicUsize::new(0));
        let executed_exec = Arc::clone(&executed);

        let ops: Vec<Value> = (0..12)
            .map(|idx| json!({ "id": format!("op-{idx}"), "tool": "list_dir", "args": { "idx": idx } }))
            .collect();

        let result = batch_read_with_executor(
            &policy,
            &json!({ "ops": ops, "concurrency": 2, "max_total_chars": 1_000 }),
            move |_policy, _tool, op_args| {
                let idx = op_args["idx"].as_u64().unwrap();
                if idx > 1 {
                    thread::sleep(Duration::from_millis(40));
                }
                executed_exec.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "payload": "x".repeat(2_000) }))
            },
        )
        .unwrap();

        assert_eq!(result["completed"], 1);
        assert_eq!(result["total"], 12);
        assert_eq!(result["truncated"], true);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["ok"], true);
        for entry in &results[1..] {
            assert_eq!(entry["ok"], false);
            assert!(entry["error"]
                .as_str()
                .unwrap()
                .contains("max_total_chars budget exceeded"));
        }

        thread::sleep(Duration::from_millis(120));
        let total_executed = executed.load(Ordering::SeqCst);
        assert!(
            total_executed < 12,
            "expected remaining queued ops to be skipped after char budget exhaustion, got {total_executed}"
        );
    }

    #[test]
    fn batch_read_enforces_sec05_across_worker_pool() {
        let dir = TestDir::new("batch-read-sec05");
        let allowed = dir.path().join("allowed");
        let sensitive_dir = allowed.join("RemoteHarnessMCP");
        fs::create_dir_all(&allowed).unwrap();
        fs::create_dir_all(&sensitive_dir).unwrap();

        let ok_file = allowed.join("ok.txt");
        let sensitive_file = sensitive_dir.join("token.json");
        let token_file = allowed.join(".mcp_token");
        fs::write(&ok_file, "visible\n").unwrap();
        fs::write(&sensitive_file, "token\n").unwrap();
        fs::write(&token_file, "secret-token\n").unwrap();

        let policy = NodePolicy {
            workspace: allowed,
            ..NodePolicy::default()
        };

        let result = batch_read(
            &policy,
            &json!({
                "ops": [
                    { "id": "ok", "tool": "read_file", "args": { "path": path_string(&ok_file) } },
                    { "id": "sec05-dir", "tool": "read_file", "args": { "path": path_string(&sensitive_file) } },
                    { "id": "sec05-file", "tool": "read_file", "args": { "path": path_string(&token_file) } },
                    { "id": "sec05-ls", "tool": "list_dir", "args": { "path": path_string(&sensitive_dir) } }
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 1);
        assert_eq!(result["total"], 4);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["ok"], true);
        assert!(results[0]["data"]["etag"]
            .as_str()
            .is_some_and(|etag| etag.starts_with("sha256:")));
        for entry in &results[1..] {
            assert_eq!(entry["ok"], false);
            assert!(entry["error"].as_str().unwrap().contains("sensitive path"));
        }
    }

    #[test]
    fn batch_edit_dry_run_does_not_touch_disk() {
        let dir = TestDir::new("batch-dry-run");
        let policy = dir.policy();
        let target = dir.path().join("dry.txt");
        let existing = dir.path().join("existing.txt");
        fs::write(&existing, "alpha").unwrap();

        let result = batch_edit(
            &policy,
            &json!({
                "dry_run": true,
                "ops": [
                    { "id": "w", "op": "write", "path": path_string(&target), "content": "abc" },
                    {
                        "id": "e",
                        "op": "edit",
                        "path": path_string(&existing),
                        "old_string": "alpha",
                        "new_string": "beta"
                    }
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["dry_run"], true);
        assert_eq!(result["completed"], 2);
        assert_eq!(result["failed"], 0);
        assert_eq!(result["stopped_early"], false);
        assert!(!target.exists());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "alpha");

        let results = result["results"].as_array().unwrap();
        assert_eq!(results[0]["data"]["op"], "write");
        assert_eq!(results[0]["data"]["bytes"], 3);
        assert_eq!(results[1]["data"]["op"], "edit");
        assert_eq!(results[1]["data"]["matches"], 1);
    }

    #[test]
    fn batch_edit_dry_run_enforces_the_edit_size_limit_before_reading() {
        let dir = TestDir::new("batch-dry-run-large");
        let policy = dir.policy();
        let target = dir.path().join("large.txt");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&target)
            .unwrap();
        file.set_len(MAX_EDIT_FILE_BYTES + 1).unwrap();
        drop(file);

        let result = batch_edit(
            &policy,
            &json!({
                "dry_run": true,
                "ops": [{
                    "id": "big",
                    "op": "edit",
                    "path": path_string(&target),
                    "old_string": "a",
                    "new_string": "b"
                }]
            }),
        )
        .unwrap();

        assert_eq!(result["failed"], 1);
        let error = result["results"][0]["error"].as_str().unwrap();
        assert!(error.contains("exceeds"), "got: {error}");
        assert!(
            error.contains(&MAX_EDIT_FILE_BYTES.to_string()),
            "got: {error}"
        );
        assert_eq!(
            fs::metadata(&target).unwrap().len(),
            MAX_EDIT_FILE_BYTES + 1
        );
    }

    #[test]
    fn batch_edit_applies_write_then_edit() {
        let dir = TestDir::new("batch-apply");
        let policy = dir.policy();
        let target = dir.path().join("apply.txt");

        let result = batch_edit(
            &policy,
            &json!({
                "ops": [
                    { "id": "w", "op": "write", "path": path_string(&target), "content": "hello" },
                    {
                        "id": "e",
                        "op": "edit",
                        "path": path_string(&target),
                        "old_string": "hello",
                        "new_string": "world"
                    }
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 2);
        assert_eq!(result["failed"], 0);
        assert_eq!(result["stopped_early"], false);
        assert_eq!(fs::read_to_string(&target).unwrap(), "world");
    }

    #[test]
    fn batch_edit_stops_on_error_by_default() {
        let dir = TestDir::new("batch-stop");
        let policy = dir.policy();
        let first = dir.path().join("first.txt");
        let missing = dir.path().join("missing.txt");
        let never = dir.path().join("never.txt");

        let result = batch_edit(
            &policy,
            &json!({
                "ops": [
                    { "id": "ok", "op": "write", "path": path_string(&first), "content": "one" },
                    {
                        "id": "bad",
                        "op": "edit",
                        "path": path_string(&missing),
                        "old_string": "x",
                        "new_string": "y"
                    },
                    { "id": "never", "op": "write", "path": path_string(&never), "content": "three" }
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 1);
        assert_eq!(result["failed"], 1);
        assert_eq!(result["total"], 3);
        assert_eq!(result["stopped_early"], true);
        assert_eq!(result["results"].as_array().unwrap().len(), 2);
        assert!(first.exists());
        assert!(!never.exists());
    }

    #[test]
    fn batch_edit_continues_when_stop_on_error_is_false() {
        let dir = TestDir::new("batch-continue");
        let policy = dir.policy();
        let first = dir.path().join("first.txt");
        let missing = dir.path().join("missing.txt");
        let last = dir.path().join("last.txt");

        let result = batch_edit(
            &policy,
            &json!({
                "stop_on_error": false,
                "ops": [
                    { "id": "ok", "op": "write", "path": path_string(&first), "content": "one" },
                    {
                        "id": "bad",
                        "op": "edit",
                        "path": path_string(&missing),
                        "old_string": "x",
                        "new_string": "y"
                    },
                    { "id": "last", "op": "write", "path": path_string(&last), "content": "three" }
                ]
            }),
        )
        .unwrap();

        assert_eq!(result["completed"], 2);
        assert_eq!(result["failed"], 1);
        assert_eq!(result["stopped_early"], false);
        assert_eq!(result["results"].as_array().unwrap().len(), 3);
        assert!(first.exists());
        assert!(last.exists());
    }

    #[test]
    fn batch_edit_rejects_invalid_operations_and_limits() {
        let dir = TestDir::new("batch-invalid");
        let policy = dir.policy();
        let target = dir.path().join("target.txt");

        let result = batch_edit(
            &policy,
            &json!({
                "ops": [{ "id": "bad", "op": "delete", "path": path_string(&target) }]
            }),
        )
        .unwrap();
        assert_eq!(result["failed"], 1);
        assert!(result["results"][0]["error"]
            .as_str()
            .unwrap()
            .contains("op must be 'edit' or 'write'"));

        let ops: Vec<Value> = (0..17)
            .map(|_| json!({ "op": "write", "path": path_string(&target), "content": "x" }))
            .collect();
        let error = batch_edit(&policy, &json!({ "ops": ops })).unwrap_err();
        assert!(error.contains("maximum of 16"));
    }
}
