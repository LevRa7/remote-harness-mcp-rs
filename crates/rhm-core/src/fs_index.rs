//! Lightweight local SQLite FTS5 file index.
//!
//! This is the Rust counterpart of the Python `core/fs_index.py` index: a small
//! per-user SQLite database that stores file paths for a handful of roots and
//! exposes millisecond filename/glob lookups.  The design constraints are the
//! same as in the reference implementation:
//!
//! * The database is stored in the user configuration directory, unless
//!   `MESH_FS_INDEX_DB` overrides it (the important test-isolation hook).
//! * `status` and `refresh` prune indexed roots that disappeared from disk.
//! * A stale index is reported explicitly by [`query_index`] when asked, so a
//!   caller can distinguish "not covered" from "covered but old".
//! * Query helpers never panic on malformed SQLite state; they return a
//!   `Result` and callers fall back to a live scan.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use notify::event::{CreateKind, ModifyKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// Environment variable that overrides the index database path.
pub const FS_INDEX_DB_ENV: &str = "MESH_FS_INDEX_DB";
/// Default age after which an indexed root is considered stale.
pub const DEFAULT_MAX_AGE_SEC: i64 = 3_600;
/// Directory depth used when refreshing a root.
pub const DEFAULT_INDEX_MAX_DEPTH: usize = 10;
/// Hard ceiling on files indexed for one root (bounds memory and DB growth).
pub const MAX_INDEX_FILES_PER_ROOT: usize = 250_000;
/// Smallest accepted `time_budget_ms`.
pub const MIN_TIME_BUDGET_MS: i64 = 100;
/// Largest accepted `time_budget_ms`.
pub const MAX_TIME_BUDGET_MS: i64 = 20_000;
/// Default refresh budget.
pub const DEFAULT_TIME_BUDGET_MS: i64 = 12_000;
/// Default interval recorded by the metadata-only `schedule` action.
pub const DEFAULT_SCHEDULE_EVERY_SEC: i64 = 1_800;
/// Quiet-window debounce applied to live filesystem watcher batches.
pub const DEFAULT_WATCH_DEBOUNCE_MS: u64 = 250;
/// Maximum coalescing delay before flushing continuous filesystem bursts.
const MAX_WATCH_DEBOUNCE_WAIT_MS: u64 = 1_000;

/// Directories that are not descended into unless they are the requested root.
/// Kept local so this module can be compiled independently of `fs_search`.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "out",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".cache",
    ".bun",
    ".npm",
    ".cargo",
    ".gradle",
    "$RECYCLE.BIN",
    "System Volume Information",
    "WinSxS",
    "Config.Msi",
    "Recovery",
];

/// Tracks a background refresh started through the tool entry point.
static BACKGROUND_RUNNING: AtomicBool = AtomicBool::new(false);
static WRITE_PROBE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Serializes tests that temporarily set `MESH_FS_INDEX_DB` (shared by the
/// `fs_search` and `fs_tools` test modules too).
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

/// Schema for the single `fs_index` MCP tool.
pub fn fs_index_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "fs_index",
        description: "Inspect or refresh the local SQLite FTS5 file index.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "refresh", "schedule"],
                    "default": "status",
                    "description": "Status report, synchronous/background refresh, or schedule metadata."
                },
                "roots": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Directories to index; defaults to the workspace."
                },
                "background": {
                    "type": "boolean",
                    "default": false,
                    "description": "Start a non-blocking refresh and return immediately."
                },
                "time_budget_ms": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": 20000,
                    "default": 12000
                },
                "every_sec": {
                    "type": "integer",
                    "minimum": 60,
                    "maximum": 86400,
                    "default": 1800,
                    "description": "Desired schedule interval (metadata only)."
                },
                "label": {
                    "type": "string",
                    "description": "Optional label recorded with a schedule request."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }]
}

// ---------------------------------------------------------------------------
// Database location
// ---------------------------------------------------------------------------

/// Resolved fallback database path (the non-environment branch).
///
/// Resolving the user config directory performs a writable-directory probe, so
/// the result is cached for the process lifetime. `FS_INDEX_DB_ENV` is checked
/// before this cache on every call: tests and embedding processes must still be
/// able to redirect the index by changing the environment variable.
static DEFAULT_DB_FALLBACK: OnceLock<PathBuf> = OnceLock::new();

/// Resolve the index database path, honouring `MESH_FS_INDEX_DB`.
///
/// Falls back to [`std::env::temp_dir`] when the resolved base directory is not
/// writable (for example on Android when `HOME` is unset or points to a
/// read-only location).
pub fn default_db_path() -> PathBuf {
    if let Some(value) = std::env::var_os(FS_INDEX_DB_ENV) {
        let trimmed = value.to_string_lossy();
        let trimmed = trimmed.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    DEFAULT_DB_FALLBACK
        .get_or_init(|| {
            let primary_dir = user_config_dir().join("remote-harness-mcp");
            if is_dir_writable(&primary_dir) {
                primary_dir.join("file_index.db")
            } else {
                std::env::temp_dir()
                    .join("remote-harness-mcp")
                    .join("file_index.db")
            }
        })
        .clone()
}

fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(
        ".rhm-write-probe-{}-{}",
        std::process::id(),
        WRITE_PROBE_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn user_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return PathBuf::from(appdata);
        }
    }

    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg);
    }

    if let Some(home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(home).join(".config");
    }

    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg_data);
    }

    std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
}

// ---------------------------------------------------------------------------
// In-memory snapshot & persistent index state
// ---------------------------------------------------------------------------

/// One indexed file entry held inside an immutable [`IndexSnapshot`].
#[derive(Debug, Clone)]
pub struct SnapshotEntry {
    pub path: String,
    pub path_key: String,
    pub root: String,
    pub name: String,
    pub mtime: Option<i64>,
    pub size: Option<i64>,
}

/// Metadata for one indexed root inside an [`IndexSnapshot`].
#[derive(Debug, Clone)]
pub struct SnapshotRootMeta {
    pub root: String,
    pub root_key: String,
    pub indexed_at: i64,
    pub file_count: i64,
    pub elapsed_ms: i64,
    pub partial: bool,
}

/// Immutable read-only in-memory snapshot of indexed roots and file entries.
///
/// Stored behind [`ArcSwapOption`] so readers query without blocking writers
/// and see an atomic generation transition after every refresh or debounced
/// watcher batch.
#[derive(Debug, Clone, Default)]
pub struct IndexSnapshot {
    pub generation: u64,
    pub roots: Vec<SnapshotRootMeta>,
    pub files_by_root: HashMap<String, Vec<SnapshotEntry>>,
    pub total_files: usize,
}

struct DbHandle {
    connection: Option<Connection>,
    last_data_version: i64,
}

impl DbHandle {
    fn new() -> Self {
        Self {
            connection: None,
            last_data_version: 0,
        }
    }

    fn ensure_connection(&mut self, db_path: &Path) -> Result<&mut Connection, String> {
        // If a database file was removed externally (e.g. unlinked on Unix),
        // drop the stale handle before opening a fresh connection.
        if self.connection.is_some() && !db_path.is_file() {
            self.connection = None;
            self.last_data_version = 0;
        }
        if self.connection.is_none() {
            let connection = open_configured_connection(db_path)?;
            self.last_data_version = query_data_version(&connection);
            self.connection = Some(connection);
        }
        Ok(self
            .connection
            .as_mut()
            .expect("connection initialized above"))
    }

    /// True if a different SQLite connection committed changes since our last
    /// check (used to keep the `ArcSwap` snapshot coherent with external tools
    /// or test fixtures that open the database directly).
    fn external_data_changed(&mut self) -> bool {
        let Some(ref connection) = self.connection else {
            return false;
        };
        let version = query_data_version(connection);
        if version != self.last_data_version {
            self.last_data_version = version;
            true
        } else {
            false
        }
    }
}

fn open_configured_connection(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create file index directory {}: {error}",
                parent.display()
            )
        })?;
    }

    let connection = Connection::open(db_path).map_err(db_err)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(db_err)?;
    connection
        .execute_batch(
            r#"PRAGMA journal_mode=WAL;
               PRAGMA synchronous=NORMAL;
               PRAGMA temp_store=MEMORY;"#,
        )
        .map_err(db_err)?;
    ensure_schema(&connection)?;
    Ok(connection)
}

fn query_data_version(connection: &Connection) -> i64 {
    connection
        .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
        .unwrap_or(0)
}

#[derive(Clone)]
struct WatchedRootEntry {
    stored_root: String,
    root_path: PathBuf,
    canonical_root: PathBuf,
    canonical_key: String,
    check_canonical_root: bool,
    needs_rescan: bool,
}

enum DebounceMsg {
    Event(notify::Result<Event>),
    Shutdown,
}

struct WatcherInner {
    roots: HashMap<String, WatchedRootEntry>,
    watcher: Option<RecommendedWatcher>,
    tx: Option<mpsc::Sender<DebounceMsg>>,
    worker: Option<JoinHandle<()>>,
    worker_alive: Arc<AtomicBool>,
    last_error: Option<String>,
}

impl WatcherInner {
    fn new() -> Self {
        Self {
            roots: HashMap::new(),
            watcher: None,
            tx: None,
            worker: None,
            worker_alive: Arc::new(AtomicBool::new(false)),
            last_error: None,
        }
    }
}

struct WatcherStatusSnapshot {
    active: bool,
    roots: Vec<WatchedRootEntry>,
    last_error: Option<String>,
}

struct WatcherManager {
    inner: Mutex<WatcherInner>,
}

impl WatcherManager {
    fn new() -> Self {
        Self {
            inner: Mutex::new(WatcherInner::new()),
        }
    }

    fn is_worker_alive(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.worker_alive.load(AtomicOrdering::Acquire)
    }

    fn status_snapshot(&self) -> WatcherStatusSnapshot {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut roots: Vec<WatchedRootEntry> = guard.roots.values().cloned().collect();
        roots.sort_by(|left, right| left.stored_root.cmp(&right.stored_root));
        WatcherStatusSnapshot {
            active: !roots.is_empty() && guard.watcher.is_some(),
            roots,
            last_error: guard.last_error.clone(),
        }
    }

    fn snapshot_roots(&self) -> Vec<WatchedRootEntry> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.roots.values().cloned().collect()
    }

    fn set_root_needs_rescan(&self, canonical_key: &str, needs_rescan: bool) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.roots.get_mut(canonical_key) {
            entry.needs_rescan = needs_rescan;
        }
    }

    fn record_error(&self, error: Option<String>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.last_error = error;
    }

    fn shutdown_watcher(&self) {
        let worker = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.roots.clear();
            guard.watcher = None;
            if let Some(tx) = guard.tx.take() {
                let _ = tx.send(DebounceMsg::Shutdown);
            }
            guard.worker.take()
        };
        join_worker_if_external(worker);
    }
}

impl Drop for WatcherManager {
    fn drop(&mut self) {
        self.shutdown_watcher();
    }
}

fn join_worker_if_external(worker: Option<JoinHandle<()>>) {
    if let Some(handle) = worker {
        if handle.thread().id() != std::thread::current().id() {
            let _ = handle.join();
        }
    }
}

struct IndexState {
    db_path: PathBuf,
    db_key: String,
    db: Mutex<DbHandle>,
    snapshot: ArcSwapOption<IndexSnapshot>,
    snapshot_gen: AtomicU64,
    watcher: WatcherManager,
    registered: bool,
}

impl std::fmt::Debug for IndexState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IndexState")
            .field("db_path", &self.db_path)
            .field("registered", &self.registered)
            .finish()
    }
}

static INDEX_REGISTRY: OnceLock<Mutex<HashMap<String, Arc<IndexState>>>> = OnceLock::new();

fn index_registry() -> &'static Mutex<HashMap<String, Arc<IndexState>>> {
    INDEX_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn new_index_state(db_path: PathBuf, db_key: String, registered: bool) -> Arc<IndexState> {
    Arc::new(IndexState {
        db_path,
        db_key,
        db: Mutex::new(DbHandle::new()),
        snapshot: ArcSwapOption::empty(),
        snapshot_gen: AtomicU64::new(0),
        watcher: WatcherManager::new(),
        registered,
    })
}

fn get_or_create_index_state(db_path: PathBuf) -> Arc<IndexState> {
    let db_key = path_key(&db_path);
    let mut guard = index_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(&db_key) {
        return Arc::clone(existing);
    }
    let state = new_index_state(db_path, db_key.clone(), true);
    guard.insert(db_key, Arc::clone(&state));
    state
}

// ---------------------------------------------------------------------------
// SQLite index
// ---------------------------------------------------------------------------

/// A handle to a file-index database.
///
/// Handles sharing the same database path reuse a persistent SQLite
/// connection (WAL mode, `busy_timeout`, `synchronous = NORMAL`), a lock-free
/// [`IndexSnapshot`] behind [`ArcSwapOption`], and a debounced
/// `notify::RecommendedWatcher` manager.
#[derive(Debug, Clone)]
pub struct FsIndex {
    inner: Arc<IndexState>,
}

impl FsIndex {
    /// Open the index at an explicit path.
    ///
    /// The parent directory is created eagerly, but the SQLite file/schema is
    /// created lazily by the first operation that needs it.  This mirrors the
    /// Python reference, where a status check before the first refresh reports
    /// `exists: false` instead of creating an empty database.
    ///
    /// Tests should use this to keep their database isolated from the real
    /// per-user index.  A path of `:memory:` is intentionally unsupported: the
    /// index relies on a file-backed WAL database on disk.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let db_path = validate_and_prepare_db_path(path.as_ref())?;
        Ok(Self {
            inner: get_or_create_index_state(db_path),
        })
    }

    /// Open an isolated index handle not shared in the process-wide registry.
    ///
    /// Dropping the last clone of an isolated handle immediately tears down its
    /// background watcher threads and closes the persistent SQLite connection.
    pub fn open_isolated(path: impl AsRef<Path>) -> Result<Self, String> {
        let db_path = validate_and_prepare_db_path(path.as_ref())?;
        let db_key = path_key(&db_path);
        Ok(Self {
            inner: new_index_state(db_path, db_key, false),
        })
    }

    /// Open the index at [`default_db_path`].
    pub fn from_env() -> Result<Self, String> {
        Self::open(default_db_path())
    }

    /// Path of the SQLite database backing this handle.
    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// Return the current immutable in-memory snapshot without acquiring any lock.
    pub fn snapshot(&self) -> Option<Arc<IndexSnapshot>> {
        self.inner.snapshot.load_full()
    }

    /// Return the currently watched root paths for this index.
    pub fn watched_roots(&self) -> Vec<String> {
        self.inner
            .watcher
            .status_snapshot()
            .roots
            .into_iter()
            .map(|entry| entry.stored_root)
            .collect()
    }

    /// True while the background watcher debounce thread is running.
    pub fn is_watcher_thread_alive(&self) -> bool {
        self.inner.watcher.is_worker_alive()
    }

    /// Start watching `roots` for live updates (indexing any unindexed root first).
    pub fn watch(&self, roots: &[PathBuf]) -> Result<Value, String> {
        for root in roots {
            self.watch_root(root)?;
        }
        let status = self.inner.watcher.status_snapshot();
        let watched: Vec<String> = status
            .roots
            .iter()
            .map(|entry| entry.stored_root.clone())
            .collect();
        Ok(json!({
            "ok": true,
            "watcher_active": status.active,
            "watched_root_count": watched.len(),
            "watched_roots": watched,
        }))
    }

    /// Ensure `root` is indexed and actively watched by `notify`.
    pub fn watch_root(&self, root: &Path) -> Result<(), String> {
        let root = absolute_path(root);
        crate::policy::check_read_path(&root)?;
        if !root.is_dir() {
            return Err(format!("Root directory not found: {}", root.display()));
        }

        let canonical_root = crate::policy::canonicalize_lossy(&root);
        let root_key = path_key(&root);
        let already_indexed = if self.inner.db_path.is_file() {
            let mut db = self
                .inner
                .db
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let connection = db.ensure_connection(&self.inner.db_path)?;
            existing_root(connection, &root_key)?
        } else {
            None
        };

        if let Some(stored_root) = already_indexed {
            if self.inner.snapshot.load().is_none() {
                let mut db = self
                    .inner
                    .db
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let connection = db.ensure_connection(&self.inner.db_path)?;
                let loaded = load_snapshot_from_conn(connection)?;
                store_snapshot(&self.inner, loaded);
            }
            watch_root_state(&self.inner, &root, &canonical_root, &stored_root)?;
        } else {
            let _ = refresh_root_state(&self.inner, &root, DEFAULT_TIME_BUDGET_MS, true)?;
        }
        Ok(())
    }

    /// Stop watching `root`, tearing down the background watcher thread when no
    /// watched roots remain.
    pub fn unwatch(&self, root: &Path) -> Result<bool, String> {
        let resolved = absolute_path(root);
        let canonical = crate::policy::canonicalize_lossy(&resolved);
        let raw_key = path_key(&resolved);
        let canonical_key = path_key(&canonical);
        Ok(unwatch_root_by_keys(
            &self.inner,
            &canonical_key,
            Some(&raw_key),
        ))
    }

    /// Stop watching all roots and join the background watcher thread.
    pub fn unwatch_all(&self) {
        self.inner.watcher.shutdown_watcher();
    }

    /// Stop all watchers, deregister this DB handle, and close the persistent
    /// SQLite connection.
    pub fn shutdown(&self) {
        self.inner.watcher.shutdown_watcher();
        if self.inner.registered {
            let mut guard = index_registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard.get(&self.inner.db_key) {
                if Arc::ptr_eq(existing, &self.inner) {
                    guard.remove(&self.inner.db_key);
                }
            }
        }
        let mut db = self
            .inner
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        db.connection = None;
        db.last_data_version = 0;
        self.inner.snapshot.store(None);
    }

    /// Remove roots that no longer exist on disk.
    ///
    /// The `files_fts` triggers remove the matching FTS rows. Returns the pruned
    /// root paths. This is called automatically by
    /// [`FsIndex::status`] and by refresh operations, matching the v0.7.6
    /// auto-prune behavior.
    pub fn prune_missing_roots(&self) -> Result<Vec<String>, String> {
        if !self.inner.db_path.is_file() {
            return Ok(Vec::new());
        }
        let pruned = {
            let mut db = self
                .inner
                .db
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ext_changed = db.external_data_changed();
            let connection = db.ensure_connection(&self.inner.db_path)?;
            let pruned = prune_conn(connection)?;
            if !pruned.is_empty() || ext_changed || self.inner.snapshot.load().is_none() {
                if !ext_changed {
                    if let Some(prev) = self.inner.snapshot.load_full() {
                        let mut next = (*prev).clone();
                        let pruned_set: HashSet<&str> = pruned.iter().map(String::as_str).collect();
                        next.roots
                            .retain(|meta| !pruned_set.contains(meta.root.as_str()));
                        for missing in &pruned {
                            next.files_by_root.remove(missing.as_str());
                        }
                        next.total_files = next.files_by_root.values().map(Vec::len).sum();
                        store_snapshot(&self.inner, next);
                    } else {
                        let loaded = load_snapshot_from_conn(connection)?;
                        store_snapshot(&self.inner, loaded);
                    }
                } else {
                    let loaded = load_snapshot_from_conn(connection)?;
                    store_snapshot(&self.inner, loaded);
                }
            }
            pruned
        };
        if !pruned.is_empty() {
            unwatch_roots_by_stored(&self.inner, &pruned);
        }
        Ok(pruned)
    }

    /// Refresh `roots` with the default time budget.
    pub fn refresh(&self, roots: &[PathBuf]) -> Result<Value, String> {
        self.refresh_with_budget(roots, DEFAULT_TIME_BUDGET_MS)
    }

    /// Refresh `roots` synchronously with an explicit time budget.
    pub fn refresh_with_budget(
        &self,
        roots: &[PathBuf],
        time_budget_ms: i64,
    ) -> Result<Value, String> {
        let pruned = if self.inner.db_path.is_file() {
            self.prune_missing_roots()?
        } else {
            Vec::new()
        };
        let budget = clamp_time_budget(time_budget_ms);
        // The request budget covers all roots, matching the Python tool's
        // per-root split.  Never drop below the accepted minimum.
        let per_root = if roots.is_empty() {
            budget
        } else {
            (budget / roots.len() as i64).max(MIN_TIME_BUDGET_MS)
        };

        let mut refreshed = Vec::new();
        let mut results = Vec::new();
        let mut errors = Vec::new();
        for root in roots {
            match refresh_root_state(&self.inner, root, per_root, true) {
                Ok(metadata) => {
                    refreshed.push(metadata.clone());
                    results.push(metadata);
                }
                Err(error) => {
                    let resolved = absolute_path(root);
                    let entry = json!({
                        "ok": false,
                        "root": resolved.to_string_lossy(),
                        "error": error,
                    });
                    errors.push(entry.clone());
                    results.push(entry);
                }
            }
        }

        let file_count: i64 = refreshed
            .iter()
            .map(|metadata| metadata["file_count"].as_i64().unwrap_or(0))
            .sum();
        let partial = refreshed
            .iter()
            .any(|metadata| metadata["partial"].as_bool() == Some(true));
        let updated_files: i64 = refreshed
            .iter()
            .map(|metadata| metadata["updated_files"].as_i64().unwrap_or(0))
            .sum();
        let unchanged_files: i64 = refreshed
            .iter()
            .map(|metadata| metadata["unchanged_files"].as_i64().unwrap_or(0))
            .sum();
        let removed_files: i64 = refreshed
            .iter()
            .map(|metadata| metadata["removed_files"].as_i64().unwrap_or(0))
            .sum();
        let refreshed_count = refreshed.len();
        let pruned_count = pruned.len();
        let ok = errors.is_empty();

        Ok(json!({
            "ok": ok,
            "action": "refresh",
            "db_path": self.inner.db_path.to_string_lossy(),
            "roots": refreshed,
            "results": results,
            "refreshed": refreshed_count,
            "file_count": file_count,
            "total_files": file_count,
            "updated_files": updated_files,
            "unchanged_files": unchanged_files,
            "removed_files": removed_files,
            "pruned_files": removed_files,
            "partial": partial,
            "errors": errors,
            "pruned_roots": pruned_count,
            "pruned": pruned,
            "time_budget_ms": budget,
            "per_root_time_budget_ms": per_root,
        }))
    }

    /// Alias for [`FsIndex::refresh_with_budget`] used internally by the tool.
    pub fn refresh_roots(&self, roots: &[PathBuf], time_budget_ms: i64) -> Result<Value, String> {
        self.refresh_with_budget(roots, time_budget_ms)
    }

    /// Refresh one root with the default time budget.
    pub fn refresh_root(&self, root: &Path) -> Result<Value, String> {
        self.refresh_root_with_budget(root, DEFAULT_TIME_BUDGET_MS)
    }

    /// Refresh one root, walking it with `ignore::WalkBuilder`.
    pub fn refresh_root_with_budget(
        &self,
        root: &Path,
        time_budget_ms: i64,
    ) -> Result<Value, String> {
        let budget = clamp_time_budget(time_budget_ms);
        // A refresh is also an auto-prune opportunity, even when the caller
        // refreshes only one root: drop every indexed root that disappeared.
        if self.inner.db_path.is_file() {
            let _ = self.prune_missing_roots()?;
        }
        refresh_root_state(&self.inner, root, budget, true)
    }

    /// Report the index state, pruning roots that no longer exist first.
    pub fn status(&self) -> Result<Value, String> {
        if !self.inner.db_path.is_file() {
            return Ok(status_payload(
                &self.inner,
                false,
                0,
                Vec::new(),
                Vec::new(),
            ));
        }

        let (pruned, root_rows) = {
            let mut db = self
                .inner
                .db
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ext_changed = db.external_data_changed();
            let connection = db.ensure_connection(&self.inner.db_path)?;
            let pruned = prune_conn(connection)?;
            if !pruned.is_empty() || ext_changed || self.inner.snapshot.load().is_none() {
                let loaded = load_snapshot_from_conn(connection)?;
                store_snapshot(&self.inner, loaded);
            }

            let mut statement = connection
                .prepare(
                    r#"SELECT root, indexed_at, file_count, elapsed_ms, partial
                       FROM roots ORDER BY indexed_at DESC"#,
                )
                .map_err(db_err)?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })
                .map_err(db_err)?;

            let mut collected = Vec::new();
            for row in rows {
                let (root, indexed_at, file_count, elapsed_ms, partial) = row.map_err(db_err)?;
                collected.push((
                    root,
                    indexed_at.unwrap_or(0),
                    file_count.unwrap_or(0),
                    elapsed_ms.unwrap_or(0),
                    partial.unwrap_or(0),
                ));
            }
            (pruned, collected)
        };

        if !pruned.is_empty() {
            unwatch_roots_by_stored(&self.inner, &pruned);
        }

        let watcher_status = self.inner.watcher.status_snapshot();
        let now = now_secs();
        let mut roots = Vec::new();
        let mut total_files: i64 = 0;
        for (root, indexed_at, file_count, elapsed_ms, partial) in root_rows {
            total_files += file_count;
            let root_key = path_key(Path::new(root.as_str()));
            let watched_entry = watcher_status
                .roots
                .iter()
                .find(|w| path_key(Path::new(&w.stored_root)) == root_key);
            roots.push(json!({
                "root": root,
                "indexed_at": indexed_at,
                "age_sec": (now - indexed_at).max(0),
                "file_count": file_count,
                "elapsed_ms": elapsed_ms,
                "partial": partial != 0,
                "complete": partial == 0,
                "watched": watched_entry.is_some(),
                "needs_rescan": watched_entry.is_some_and(|w| w.needs_rescan),
            }));
        }

        Ok(status_payload(
            &self.inner,
            self.inner.db_path.is_file(),
            total_files,
            pruned,
            roots,
        ))
    }

    /// Query an indexed root via the lock-free [`IndexSnapshot`] when
    /// available.  Returns `None` when the root is not covered.
    ///
    /// When `report_stale` is true and the covering root is older than
    /// [`DEFAULT_MAX_AGE_SEC`], a stale marker object is returned instead.
    pub fn query(
        &self,
        root: &Path,
        pattern: &str,
        max_depth: Option<usize>,
        max_results: usize,
        report_stale: bool,
    ) -> Result<Option<Value>, String> {
        let started = Instant::now();
        let pattern_text = pattern.trim();
        if pattern_text.is_empty() {
            return Err("pattern is required and must be a non-empty string".to_string());
        }
        if !self.inner.db_path.is_file() {
            return Ok(None);
        }

        let snapshot = self.ensure_fresh_snapshot_for_read()?;
        let base = absolute_path(root);
        let coverage = coverage_from_snapshot(&snapshot, &base, DEFAULT_MAX_AGE_SEC);
        if !coverage.covered {
            return Ok(None);
        }

        let Some(covering_root) = coverage.root.as_deref() else {
            return Ok(None);
        };

        if !coverage.fresh {
            if coverage.stale && report_stale {
                return Ok(Some(json!({
                    "files": [],
                    "count": 0,
                    "truncated": false,
                    "partial": coverage.partial,
                    "backend": "sqlite_fts5",
                    "indexed": true,
                    "stale": true,
                    "age_sec": coverage.age_sec,
                    "root": covering_root,
                    "note": format!(
                        "Local file index is stale for {} (age {}s > {}s); run fs_index(action='refresh') or retry with a live scan.",
                        covering_root, coverage.age_sec, DEFAULT_MAX_AGE_SEC
                    ),
                })));
            }
            return Ok(None);
        }

        let matcher = PatternMatcher::new(pattern_text)?;
        let base_key = path_key(&base);
        let base_prefix = if base_key == "/" {
            "/".to_string()
        } else {
            format!("{}/", base_key.trim_end_matches('/'))
        };

        let entries = snapshot
            .files_by_root
            .get(covering_root)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut matched = Vec::new();
        for entry in entries {
            let relative = if entry.path_key == base_key {
                entry.name.as_str()
            } else if let Some(relative) = entry.path_key.strip_prefix(base_prefix.as_str()) {
                relative
            } else {
                continue;
            };

            if max_depth.is_some_and(|limit| relative.matches('/').count() > limit) {
                continue;
            }

            if !matcher.matches(relative, &entry.name) {
                continue;
            }
            // Defense-in-depth: an index built by an older version or modified
            // externally may still contain sensitive rows, so never surface them.
            if crate::policy::is_sensitive_read_path(Path::new(entry.path.as_str())) {
                continue;
            }
            matched.push(entry.path.clone());
        }

        matched.sort();
        matched.dedup();
        let truncated = matched.len() > max_results;
        matched.truncate(max_results);
        let count = matched.len();

        Ok(Some(json!({
            "files": matched,
            "count": count,
            "truncated": truncated,
            "partial": coverage.partial,
            "backend": "sqlite_fts5",
            "indexed": true,
            "stale": false,
            "root": covering_root,
            "age_sec": coverage.age_sec,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "note": "[VERIFIED BY TOOL] paths come from the local SQLite file index",
        })))
    }

    fn ensure_fresh_snapshot_for_read(&self) -> Result<Arc<IndexSnapshot>, String> {
        let current = self.inner.snapshot.load_full();
        if let Ok(mut db) = self.inner.db.try_lock() {
            let need_reload =
                current.is_none() || db.connection.is_none() || db.external_data_changed();
            if need_reload {
                let connection = db.ensure_connection(&self.inner.db_path)?;
                let loaded = load_snapshot_from_conn(connection)?;
                store_snapshot(&self.inner, loaded);
                return Ok(self
                    .inner
                    .snapshot
                    .load_full()
                    .unwrap_or_else(|| Arc::new(IndexSnapshot::default())));
            }
            if let Some(snap) = current {
                return Ok(snap);
            }
        }

        // If a writer currently holds the DB lock, readers remain lock-free
        // whenever a snapshot is already published.
        if let Some(snap) = current {
            return Ok(snap);
        }

        let mut db = self
            .inner
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(snap) = self.inner.snapshot.load_full() {
            return Ok(snap);
        }
        let connection = db.ensure_connection(&self.inner.db_path)?;
        let loaded = load_snapshot_from_conn(connection)?;
        store_snapshot(&self.inner, loaded);
        Ok(self
            .inner
            .snapshot
            .load_full()
            .unwrap_or_else(|| Arc::new(IndexSnapshot::default())))
    }
}

fn validate_and_prepare_db_path(path: &Path) -> Result<PathBuf, String> {
    let db_path = path.to_path_buf();
    if db_path.as_os_str().is_empty() {
        return Err("file index database path must not be empty".to_string());
    }
    if let Some(parent) = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create file index directory {}: {error}",
                parent.display()
            )
        })?;
    }
    Ok(db_path)
}

fn status_payload(
    state: &IndexState,
    exists: bool,
    total_files: i64,
    pruned: Vec<String>,
    roots: Vec<Value>,
) -> Value {
    let watcher_status = state.watcher.status_snapshot();
    let snap = state.snapshot.load_full();
    let snapshot_generation = snap.as_ref().map_or(0, |s| s.generation);
    let snapshot_file_count = snap.as_ref().map_or(0, |s| s.total_files);
    let snapshot_root_count = snap.as_ref().map_or(0, |s| s.roots.len());
    let watched_roots: Vec<String> = watcher_status
        .roots
        .iter()
        .map(|entry| entry.stored_root.clone())
        .collect();
    let watchers: Vec<Value> = watcher_status
        .roots
        .iter()
        .map(|entry| {
            json!({
                "root": entry.stored_root,
                "canonical_root": entry.canonical_root.to_string_lossy(),
                "needs_rescan": entry.needs_rescan,
            })
        })
        .collect();
    let pruned_count = pruned.len();

    json!({
        "db_path": state.db_path.to_string_lossy(),
        "exists": exists,
        "has_fts5": true,
        "bg_running": BACKGROUND_RUNNING.load(AtomicOrdering::Relaxed),
        "total_files": total_files,
        "pruned_roots": pruned_count,
        "pruned": pruned,
        "roots": roots,
        "watcher_active": watcher_status.active,
        "watched_root_count": watched_roots.len(),
        "watched_roots": watched_roots,
        "watchers": watchers,
        "watcher_error": watcher_status.last_error,
        "snapshot_loaded": snap.is_some(),
        "snapshot_generation": snapshot_generation,
        "snapshot_file_count": snapshot_file_count,
        "snapshot": {
            "loaded": snap.is_some(),
            "generation": snapshot_generation,
            "file_count": snapshot_file_count,
            "root_count": snapshot_root_count,
        },
    })
}

struct WalkOutcome {
    scanned_files: Vec<(String, String, i64, i64)>,
    scanned_dirs: usize,
    pruned_dirs: usize,
    partial: bool,
}

fn collect_walk_files(
    walk_target: &Path,
    root: &Path,
    canonical_root: &Path,
    check_canonical_root: bool,
    max_depth: usize,
    max_files: usize,
    deadline: Option<Instant>,
) -> WalkOutcome {
    let pruned_dirs = Arc::new(AtomicUsize::new(0));
    let pruned_counter = Arc::clone(&pruned_dirs);
    let walk_root = root.to_path_buf();
    let walk_canonical_root = canonical_root.to_path_buf();

    let mut builder = WalkBuilder::new(walk_target);
    builder.standard_filters(false);
    builder.follow_links(false);
    builder.max_depth(Some(max_depth));
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 && entry.path() == walk_root.as_path() {
            return true;
        }
        let path = entry.path();
        // SEC-05: never descend into sensitive credential/config
        // directories and never index sensitive files, regardless of any
        // skip-dir/inclusion rules.  The fast, symlink-aware check keeps
        // large roots fast; unknown-type entries fail closed and are
        // canonicalized so an innocuously named link cannot point the walk
        // at a protected location.
        let is_symlink = entry
            .file_type()
            .is_none_or(|file_type| file_type.is_symlink());
        if is_sensitive_walk_path(
            path,
            is_symlink,
            &walk_root,
            &walk_canonical_root,
            check_canonical_root,
        ) {
            if entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
            {
                pruned_counter.fetch_add(1, AtomicOrdering::Relaxed);
            }
            return false;
        }
        match entry.file_type() {
            Some(file_type) if file_type.is_dir() => {
                let name = entry.file_name().to_string_lossy().into_owned();
                if should_skip_dir(&name) {
                    pruned_counter.fetch_add(1, AtomicOrdering::Relaxed);
                    false
                } else {
                    true
                }
            }
            _ => true,
        }
    });

    // Each entry carries its `mtime` (nanoseconds) and size so a refresh
    // can leave unchanged SQLite rows and their FTS entries untouched.
    let mut scanned_files: Vec<(String, String, i64, i64)> = Vec::new();
    let mut scanned_dirs = 0usize;
    let mut partial = false;

    for entry in builder.build() {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            partial = true;
            break;
        }

        let Ok(entry) = entry else {
            continue;
        };
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            scanned_dirs += 1;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        if scanned_files.len() >= max_files {
            // Stop cleanly instead of buffering an unbounded root in memory.
            partial = true;
            break;
        }

        let path = entry.path();
        // Defense-in-depth for walker configurations that bypass
        // `filter_entry`: a sensitive path must never reach SQLite.
        let is_symlink = entry
            .file_type()
            .is_none_or(|file_type| file_type.is_symlink());
        if is_sensitive_walk_path(path, is_symlink, root, canonical_root, check_canonical_root) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let (mtime, size) = file_stamp(&metadata);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        scanned_files.push((path.to_string_lossy().into_owned(), name, mtime, size));
    }

    WalkOutcome {
        scanned_files,
        scanned_dirs,
        pruned_dirs: pruned_dirs.load(AtomicOrdering::Relaxed),
        partial,
    }
}

fn refresh_root_state(
    state: &Arc<IndexState>,
    root: &Path,
    budget: i64,
    ensure_watch: bool,
) -> Result<Value, String> {
    let root = absolute_path(root);

    // Direct roots are vetted at the tool layer; keep the public index API
    // from recording a sensitive root as well (SEC-05).
    crate::policy::check_read_path(&root)?;

    if !root.is_dir() {
        return Err(format!("Root directory not found: {}", root.display()));
    }

    let started = Instant::now();
    let deadline = started + Duration::from_millis(budget as u64);
    let root_key = path_key(&root);
    let root_text = root.to_string_lossy().into_owned();

    // `absolute_path` only normalizes lexically (preserving the caller's
    // prefix in query results), so resolve the walk root once here.  Entries
    // below a symlinked/junctioned root can then be checked against their
    // canonical mapping without a per-entry canonicalization syscall.
    let canonical_root = crate::policy::canonicalize_lossy(&root);
    let check_canonical_root = canonical_root != root;

    let outcome = collect_walk_files(
        &root,
        &root,
        &canonical_root,
        check_canonical_root,
        DEFAULT_INDEX_MAX_DEPTH.saturating_add(1),
        MAX_INDEX_FILES_PER_ROOT,
        Some(deadline),
    );

    let file_count = outcome.scanned_files.len();
    let elapsed_ms = started.elapsed().as_millis() as i64;
    let indexed_at = now_secs();

    let stored_root = {
        let mut db = state
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ext_changed = db.external_data_changed();
        if ext_changed {
            state.snapshot.store(None);
        }
        let connection = db.ensure_connection(&state.db_path)?;
        let stored_root = existing_root(connection, &root_key)?.unwrap_or(root_text);
        let existing = load_root_signatures(connection, &stored_root)?;
        let transaction = connection.transaction().map_err(db_err)?;

        let mut updated_files = 0usize;
        let mut unchanged_files = 0usize;
        {
            let mut statement = transaction
                .prepare(
                    r#"INSERT INTO files(path, root, name, mtime, size)
                       VALUES (?1, ?2, ?3, ?4, ?5)
                       ON CONFLICT(path) DO UPDATE SET
                           root = excluded.root,
                           name = excluded.name,
                           mtime = excluded.mtime,
                           size = excluded.size"#,
                )
                .map_err(db_err)?;
            for (path, name, mtime, size) in &outcome.scanned_files {
                // Incremental refresh: an unchanged path with the same
                // nanosecond mtime and byte size is already correct in SQLite
                // (and therefore in the FTS index), so skip the write.
                if existing
                    .get(path.as_str())
                    .is_some_and(|(old_mtime, old_size)| {
                        *old_mtime == Some(*mtime) && *old_size == Some(*size)
                    })
                {
                    unchanged_files += 1;
                    continue;
                }
                statement
                    .execute(params![
                        path.as_str(),
                        stored_root.as_str(),
                        name.as_str(),
                        mtime,
                        size
                    ])
                    .map_err(db_err)?;
                updated_files += 1;
            }
        }

        // Prune files deleted since the previous refresh.  Only a complete walk
        // can distinguish "deleted" from "not reached because the budget was
        // exhausted", so a partial refresh keeps the old rows instead of losing
        // index coverage.
        let mut removed_files = 0usize;
        if !outcome.partial {
            let scanned: HashSet<&str> = outcome
                .scanned_files
                .iter()
                .map(|(path, _, _, _)| path.as_str())
                .collect();
            let mut statement = transaction
                .prepare("DELETE FROM files WHERE path = ?1 AND root = ?2")
                .map_err(db_err)?;
            for path in existing.keys() {
                if !scanned.contains(path.as_str()) {
                    statement
                        .execute(params![path.as_str(), stored_root.as_str()])
                        .map_err(db_err)?;
                    removed_files += 1;
                }
            }
        }

        transaction
            .execute(
                r#"INSERT OR REPLACE INTO roots
                   (root, indexed_at, file_count, elapsed_ms, partial)
                   VALUES (?1, ?2, ?3, ?4, ?5)"#,
                params![
                    stored_root.as_str(),
                    indexed_at,
                    file_count as i64,
                    elapsed_ms,
                    outcome.partial as i64
                ],
            )
            .map_err(db_err)?;
        // The files_fts triggers keep the external-content FTS table in sync
        // with these content rows; a full rebuild here would be redundant.
        transaction.commit().map_err(db_err)?;

        let snapshot_entries = if outcome.partial {
            load_root_entries(connection, &stored_root)?
        } else {
            outcome
                .scanned_files
                .iter()
                .map(|(path, name, mtime, size)| SnapshotEntry {
                    path: path.clone(),
                    path_key: path_key(Path::new(path.as_str())),
                    root: stored_root.clone(),
                    name: name.clone(),
                    mtime: Some(*mtime),
                    size: Some(*size),
                })
                .collect()
        };
        let meta = SnapshotRootMeta {
            root: stored_root.clone(),
            root_key: path_key(Path::new(stored_root.as_str())),
            indexed_at,
            file_count: file_count as i64,
            elapsed_ms,
            partial: outcome.partial,
        };
        update_snapshot_root(state, connection, meta, snapshot_entries)?;

        // Start/ensure live watching after committing and dropping DB lock.
        (stored_root, updated_files, unchanged_files, removed_files)
    };

    let (stored_root, updated_files, unchanged_files, removed_files) = stored_root;
    if ensure_watch {
        if let Err(error) = watch_root_state(state, &root, &canonical_root, &stored_root) {
            state.watcher.record_error(Some(error));
        }
    }

    Ok(json!({
        "ok": true,
        "root": stored_root,
        "file_count": file_count,
        "updated_files": updated_files,
        "unchanged_files": unchanged_files,
        "removed_files": removed_files,
        "pruned_files": removed_files,
        "scanned_dirs": outcome.scanned_dirs,
        "pruned_dirs": outcome.pruned_dirs,
        "partial": outcome.partial,
        "elapsed_ms": elapsed_ms,
        "time_budget_ms": budget,
    }))
}

fn coverage_from_snapshot(snapshot: &IndexSnapshot, base: &Path, max_age_sec: i64) -> Coverage {
    let base_key = path_key(base);
    let now = now_secs();
    let mut stale: Option<(String, i64, bool)> = None;

    for meta in &snapshot.roots {
        if !path_covers(&meta.root_key, &base_key) {
            continue;
        }
        let age_sec = (now - meta.indexed_at).max(0);
        if max_age_sec <= 0 || age_sec <= max_age_sec {
            return Coverage {
                covered: true,
                fresh: true,
                stale: false,
                root: Some(meta.root.clone()),
                age_sec,
                partial: meta.partial,
            };
        }
        if stale.is_none() {
            stale = Some((meta.root.clone(), age_sec, meta.partial));
        }
    }

    if let Some((root, age_sec, partial)) = stale {
        return Coverage {
            covered: true,
            fresh: false,
            stale: true,
            root: Some(root),
            age_sec,
            partial,
        };
    }

    Coverage {
        covered: false,
        fresh: false,
        stale: false,
        root: None,
        age_sec: 0,
        partial: false,
    }
}

struct Coverage {
    covered: bool,
    fresh: bool,
    stale: bool,
    root: Option<String>,
    age_sec: i64,
    partial: bool,
}

fn db_err(error: rusqlite::Error) -> String {
    format!("file index database error: {error}")
}

/// Sensitive-path check for one directory-walk entry.
///
/// Mirrors `fs_search`'s walker: the cheap lexical check is enough for ordinary
/// entries because `filter_entry` is combined with `follow_links(false)` and a
/// vetted root.  Symlinks and unknown-type entries are canonicalized, and a
/// lexically-normalized root that resolves through a symlink/junction is also
/// checked via its canonical mapping so an innocuous visible path cannot hide a
/// protected credential directory.
fn is_sensitive_walk_path(
    path: &Path,
    is_symlink: bool,
    root: &Path,
    canonical_root: &Path,
    check_canonical_root: bool,
) -> bool {
    if crate::policy::is_sensitive_read_path_fast(path, is_symlink) {
        return true;
    }
    if check_canonical_root {
        if let Ok(relative) = path.strip_prefix(root) {
            let canonical_path = canonical_root.join(relative);
            if crate::policy::is_sensitive_read_path_fast(&canonical_path, is_symlink) {
                return true;
            }
        }
    }
    false
}

/// Nanosecond mtime plus byte size, stored in SQLite to detect changed files.
///
/// Nanosecond precision matters here: a same-size edit within the same second
/// must still invalidate the cached row on filesystems that expose it.
fn file_stamp(metadata: &fs::Metadata) -> (i64, i64) {
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    (mtime, size)
}

/// Stored `(mtime, size)` pair for a file row.  `None` marks rows written by an
/// older schema revision before incremental refresh existed.
type FileSignature = (Option<i64>, Option<i64>);

fn load_root_signatures(
    connection: &Connection,
    root: &str,
) -> Result<HashMap<String, FileSignature>, String> {
    let mut statement = connection
        .prepare("SELECT path, mtime, size FROM files WHERE root = ?1")
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![root], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(db_err)?;
    let mut signatures = HashMap::new();
    for row in rows {
        let (path, mtime, size) = row.map_err(db_err)?;
        signatures.insert(path, (mtime, size));
    }
    Ok(signatures)
}

fn ensure_schema(connection: &Connection) -> Result<(), String> {
    let had_fts: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'files_fts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);

    connection
        .execute_batch(
            r#"CREATE TABLE IF NOT EXISTS roots (
                   root TEXT PRIMARY KEY,
                   indexed_at INTEGER,
                   file_count INTEGER,
                   elapsed_ms INTEGER,
                   partial INTEGER
               );
               CREATE TABLE IF NOT EXISTS files (
                   path TEXT PRIMARY KEY,
                   root TEXT NOT NULL,
                   name TEXT NOT NULL,
                   mtime INTEGER,
                   size INTEGER
               );
               CREATE INDEX IF NOT EXISTS idx_files_root ON files(root);
               CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
                   path,
                   name,
                   content='files',
                   content_rowid='rowid',
                   tokenize='unicode61'
               );
               CREATE TRIGGER IF NOT EXISTS files_fts_ai AFTER INSERT ON files BEGIN
                   INSERT INTO files_fts(rowid, path, name)
                   VALUES (new.rowid, new.path, new.name);
               END;
               CREATE TRIGGER IF NOT EXISTS files_fts_ad AFTER DELETE ON files BEGIN
                   INSERT INTO files_fts(files_fts, rowid, path, name)
                   VALUES ('delete', old.rowid, old.path, old.name);
               END;
               CREATE TRIGGER IF NOT EXISTS files_fts_au AFTER UPDATE ON files BEGIN
                   INSERT INTO files_fts(files_fts, rowid, path, name)
                   VALUES ('delete', old.rowid, old.path, old.name);
                   INSERT INTO files_fts(rowid, path, name)
                   VALUES (new.rowid, new.path, new.name);
               END;"#,
        )
        .map_err(db_err)?;

    // Older databases predate the incremental-refresh stamp columns.  Add them
    // in place; existing rows have NULL stamps and are simply re-indexed once.
    ensure_file_columns(connection)?;

    // If the virtual table did not exist yet but content rows did (for example
    // an old database from before FTS was enabled), populate it once.
    if !had_fts {
        rebuild_fts(connection)?;
    }
    Ok(())
}

fn ensure_file_columns(connection: &Connection) -> Result<(), String> {
    let mut has_mtime = false;
    let mut has_size = false;
    {
        let mut statement = connection
            .prepare("PRAGMA table_info(files)")
            .map_err(db_err)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(db_err)?;
        for row in rows {
            match row.map_err(db_err)?.as_str() {
                "mtime" => has_mtime = true,
                "size" => has_size = true,
                _ => {}
            }
        }
    }

    if !has_mtime {
        connection
            .execute("ALTER TABLE files ADD COLUMN mtime INTEGER", [])
            .map_err(db_err)?;
    }
    if !has_size {
        connection
            .execute("ALTER TABLE files ADD COLUMN size INTEGER", [])
            .map_err(db_err)?;
    }
    Ok(())
}

fn rebuild_fts(connection: &Connection) -> Result<(), String> {
    connection
        .execute("INSERT INTO files_fts(files_fts) VALUES('rebuild')", [])
        .map_err(db_err)?;
    Ok(())
}

fn prune_conn(connection: &mut Connection) -> Result<Vec<String>, String> {
    let roots = {
        let mut statement = connection
            .prepare("SELECT root FROM roots")
            .map_err(db_err)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut roots = Vec::new();
        for row in rows {
            roots.push(row.map_err(db_err)?);
        }
        roots
    };

    let missing: Vec<String> = roots
        .into_iter()
        .filter(|root| !Path::new(root.as_str()).is_dir())
        .collect();
    if missing.is_empty() {
        return Ok(missing);
    }

    let transaction = connection.transaction().map_err(db_err)?;
    for root in &missing {
        transaction
            .execute("DELETE FROM files WHERE root = ?1", params![root.as_str()])
            .map_err(db_err)?;
        transaction
            .execute("DELETE FROM roots WHERE root = ?1", params![root.as_str()])
            .map_err(db_err)?;
    }
    // DELETE triggers already removed the matching files_fts rows.
    transaction.commit().map_err(db_err)?;
    Ok(missing)
}

fn existing_root(connection: &Connection, key: &str) -> Result<Option<String>, String> {
    let mut statement = connection
        .prepare("SELECT root FROM roots")
        .map_err(db_err)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(db_err)?;
    for row in rows {
        let root = row.map_err(db_err)?;
        if path_key(Path::new(root.as_str())) == key {
            return Ok(Some(root));
        }
    }
    Ok(None)
}

fn load_root_entries(connection: &Connection, root: &str) -> Result<Vec<SnapshotEntry>, String> {
    let mut statement = connection
        .prepare("SELECT path, name, mtime, size FROM files WHERE root = ?1")
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![root], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .map_err(db_err)?;
    let mut entries = Vec::new();
    for row in rows {
        let (path, name, mtime, size) = row.map_err(db_err)?;
        let key = path_key(Path::new(path.as_str()));
        entries.push(SnapshotEntry {
            path,
            path_key: key,
            root: root.to_string(),
            name,
            mtime,
            size,
        });
    }
    Ok(entries)
}

fn load_snapshot_from_conn(connection: &Connection) -> Result<IndexSnapshot, String> {
    let roots = {
        let mut statement = connection
            .prepare(
                "SELECT root, indexed_at, file_count, elapsed_ms, partial FROM roots ORDER BY indexed_at DESC",
            )
            .map_err(db_err)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (root, indexed_at, file_count, elapsed_ms, partial) = row.map_err(db_err)?;
            let root_key = path_key(Path::new(root.as_str()));
            out.push(SnapshotRootMeta {
                root,
                root_key,
                indexed_at: indexed_at.unwrap_or(0),
                file_count: file_count.unwrap_or(0),
                elapsed_ms: elapsed_ms.unwrap_or(0),
                partial: partial.unwrap_or(0) != 0,
            });
        }
        out
    };

    let mut files_by_root: HashMap<String, Vec<SnapshotEntry>> = HashMap::new();
    for meta in &roots {
        files_by_root.insert(meta.root.clone(), Vec::new());
    }

    {
        let mut statement = connection
            .prepare("SELECT path, root, name, mtime, size FROM files")
            .map_err(db_err)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(db_err)?;
        for row in rows {
            let (path, root, name, mtime, size) = row.map_err(db_err)?;
            let key = path_key(Path::new(path.as_str()));
            files_by_root
                .entry(root.clone())
                .or_default()
                .push(SnapshotEntry {
                    path,
                    path_key: key,
                    root,
                    name,
                    mtime,
                    size,
                });
        }
    }

    let total_files = files_by_root.values().map(Vec::len).sum();
    Ok(IndexSnapshot {
        generation: 0,
        roots,
        files_by_root,
        total_files,
    })
}

fn store_snapshot(state: &IndexState, mut snapshot: IndexSnapshot) {
    snapshot.generation = state.snapshot_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1;
    snapshot.total_files = snapshot.files_by_root.values().map(Vec::len).sum();
    snapshot
        .roots
        .sort_by_key(|left| std::cmp::Reverse(left.indexed_at));
    state.snapshot.store(Some(Arc::new(snapshot)));
}

fn update_snapshot_root(
    state: &IndexState,
    connection: &Connection,
    meta: SnapshotRootMeta,
    entries: Vec<SnapshotEntry>,
) -> Result<(), String> {
    if let Some(prev) = state.snapshot.load_full() {
        let mut next = (*prev).clone();
        next.roots.retain(|existing| existing.root != meta.root);
        next.files_by_root.insert(meta.root.clone(), entries);
        next.roots.push(meta);
        store_snapshot(state, next);
        return Ok(());
    }
    let snapshot = load_snapshot_from_conn(connection)?;
    store_snapshot(state, snapshot);
    Ok(())
}

// ---------------------------------------------------------------------------
// Live filesystem watcher (notify)
// ---------------------------------------------------------------------------

fn watch_root_state(
    state: &Arc<IndexState>,
    root_path: &Path,
    canonical_root: &Path,
    stored_root: &str,
) -> Result<(), String> {
    crate::policy::check_read_path(root_path)?;
    crate::policy::check_read_path(canonical_root)?;
    let canonical_key = path_key(canonical_root);
    let check_canonical_root = canonical_root != root_path;

    let mut worker_to_join: Option<JoinHandle<()>> = None;
    let outcome = {
        let mut guard = state
            .watcher
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if guard.watcher.is_none() || guard.tx.is_none() || guard.worker.is_none() {
            let (tx, rx) = mpsc::channel::<DebounceMsg>();
            let event_tx = tx.clone();
            let watcher = RecommendedWatcher::new(
                move |result| {
                    let _ = event_tx.send(DebounceMsg::Event(result));
                },
                Config::default(),
            )
            .map_err(|error| format!("failed to initialize filesystem watcher: {error}"))?;

            guard.worker_alive.store(true, AtomicOrdering::Release);
            let alive_flag = Arc::clone(&guard.worker_alive);
            let weak_state = Arc::downgrade(state);
            let worker = match std::thread::Builder::new()
                .name("rhm-fs-index-watcher".to_string())
                .spawn(move || watcher_worker_loop(rx, weak_state, alive_flag))
            {
                Ok(handle) => handle,
                Err(error) => {
                    guard.worker_alive.store(false, AtomicOrdering::Release);
                    return Err(format!(
                        "failed to spawn filesystem watcher thread: {error}"
                    ));
                }
            };

            guard.watcher = Some(watcher);
            guard.tx = Some(tx);
            guard.worker = Some(worker);
        }

        if let Some(existing) = guard.roots.get_mut(&canonical_key) {
            existing.stored_root = stored_root.to_string();
            existing.root_path = root_path.to_path_buf();
            existing.canonical_root = canonical_root.to_path_buf();
            existing.check_canonical_root = check_canonical_root;
            existing.needs_rescan = false;
            guard.last_error = None;
            Ok(())
        } else {
            let watch_result = guard
                .watcher
                .as_mut()
                .expect("watcher initialized above")
                .watch(canonical_root, RecursiveMode::Recursive);
            match watch_result {
                Ok(()) => {
                    guard.roots.insert(
                        canonical_key.clone(),
                        WatchedRootEntry {
                            stored_root: stored_root.to_string(),
                            root_path: root_path.to_path_buf(),
                            canonical_root: canonical_root.to_path_buf(),
                            canonical_key,
                            check_canonical_root,
                            needs_rescan: false,
                        },
                    );
                    guard.last_error = None;
                    Ok(())
                }
                Err(error) => {
                    if guard.roots.is_empty() {
                        guard.watcher = None;
                        if let Some(tx) = guard.tx.take() {
                            let _ = tx.send(DebounceMsg::Shutdown);
                        }
                        worker_to_join = guard.worker.take();
                    }
                    Err(format!(
                        "failed to watch root {}: {error}",
                        canonical_root.display()
                    ))
                }
            }
        }
    };

    join_worker_if_external(worker_to_join);
    outcome
}

fn unwatch_root_by_keys(state: &IndexState, canonical_key: &str, raw_key: Option<&str>) -> bool {
    let mut worker_to_join: Option<JoinHandle<()>> = None;
    let removed = {
        let mut guard = state
            .watcher
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matched_key = if guard.roots.contains_key(canonical_key) {
            Some(canonical_key.to_string())
        } else if let Some(raw) = raw_key {
            guard
                .roots
                .iter()
                .find(|(_, entry)| path_key(&entry.root_path) == raw)
                .map(|(key, _)| key.clone())
        } else {
            None
        };

        let Some(key) = matched_key else {
            return false;
        };
        let Some(entry) = guard.roots.remove(&key) else {
            return false;
        };
        if let Some(ref mut watcher) = guard.watcher {
            let _ = watcher.unwatch(&entry.canonical_root);
        }
        if guard.roots.is_empty() {
            guard.watcher = None;
            if let Some(tx) = guard.tx.take() {
                let _ = tx.send(DebounceMsg::Shutdown);
            }
            worker_to_join = guard.worker.take();
        }
        true
    };
    join_worker_if_external(worker_to_join);
    removed
}

fn unwatch_roots_by_stored(state: &IndexState, stored_roots: &[String]) {
    let keys: HashSet<String> = stored_roots
        .iter()
        .map(|root| path_key(Path::new(root.as_str())))
        .collect();
    let mut worker_to_join: Option<JoinHandle<()>> = None;
    {
        let mut guard = state
            .watcher
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let to_remove: Vec<String> = guard
            .roots
            .iter()
            .filter(|(_, entry)| {
                keys.contains(&path_key(Path::new(&entry.stored_root)))
                    || keys.contains(&path_key(&entry.root_path))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in to_remove {
            if let Some(entry) = guard.roots.remove(&key) {
                if let Some(ref mut watcher) = guard.watcher {
                    let _ = watcher.unwatch(&entry.canonical_root);
                }
            }
        }
        if guard.roots.is_empty() {
            guard.watcher = None;
            if let Some(tx) = guard.tx.take() {
                let _ = tx.send(DebounceMsg::Shutdown);
            }
            worker_to_join = guard.worker.take();
        }
    }
    join_worker_if_external(worker_to_join);
}

fn watcher_worker_loop(
    rx: mpsc::Receiver<DebounceMsg>,
    weak_state: Weak<IndexState>,
    worker_alive: Arc<AtomicBool>,
) {
    struct AliveGuard(Arc<AtomicBool>);
    impl Drop for AliveGuard {
        fn drop(&mut self) {
            self.0.store(false, AtomicOrdering::Release);
        }
    }
    let _alive_guard = AliveGuard(worker_alive);

    let debounce = Duration::from_millis(DEFAULT_WATCH_DEBOUNCE_MS);
    let max_wait = Duration::from_millis(MAX_WATCH_DEBOUNCE_WAIT_MS);
    let mut pending: Vec<notify::Result<Event>> = Vec::new();
    let mut first_event_at: Option<Instant> = None;
    let mut deadline: Option<Instant> = None;

    loop {
        if pending.is_empty() {
            match rx.recv() {
                Ok(DebounceMsg::Event(event)) => {
                    let now = Instant::now();
                    pending.push(event);
                    first_event_at = Some(now);
                    deadline = Some(now + debounce);
                }
                Ok(DebounceMsg::Shutdown) | Err(_) => break,
            }
            continue;
        }

        let Some(due) = deadline else {
            continue;
        };
        let timeout = due.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            let batch = std::mem::take(&mut pending);
            first_event_at = None;
            deadline = None;
            if let Some(state) = weak_state.upgrade() {
                flush_watcher_batch(&state, batch);
            } else {
                break;
            }
            continue;
        }

        match rx.recv_timeout(timeout) {
            Ok(DebounceMsg::Event(event)) => {
                pending.push(event);
                let now = Instant::now();
                let start = first_event_at.unwrap_or(now);
                deadline = Some((now + debounce).min(start + max_wait));
            }
            Ok(DebounceMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let batch = std::mem::take(&mut pending);
                first_event_at = None;
                deadline = None;
                if let Some(state) = weak_state.upgrade() {
                    flush_watcher_batch(&state, batch);
                } else {
                    break;
                }
            }
        }
    }
}

#[derive(Default)]
struct PendingRootBatch {
    needs_rescan: bool,
    removed: Vec<PathBuf>,
    upserts: Vec<PathBuf>,
    dir_scans: HashSet<String>,
}

struct RootDelta {
    entry: WatchedRootEntry,
    remove_keys: HashSet<String>,
    upserts: HashMap<String, (String, String, i64, i64)>,
}

fn flush_watcher_batch(state: &Arc<IndexState>, batch: Vec<notify::Result<Event>>) {
    let watched_roots = state.watcher.snapshot_roots();
    if watched_roots.is_empty() || batch.is_empty() {
        return;
    }

    let mut per_root: Vec<PendingRootBatch> = (0..watched_roots.len())
        .map(|_| Default::default())
        .collect();

    for result in batch {
        match result {
            Err(error) => {
                let mut matched_any = false;
                for path in &error.paths {
                    for (idx, root_entry) in watched_roots.iter().enumerate() {
                        if relative_to_watched_root(path, root_entry).is_some() {
                            per_root[idx].needs_rescan = true;
                            matched_any = true;
                        }
                    }
                }
                if !matched_any {
                    for item in &mut per_root {
                        item.needs_rescan = true;
                    }
                }
            }
            Ok(event) => {
                if event.need_rescan() {
                    let mut matched_any = false;
                    for path in &event.paths {
                        for (idx, root_entry) in watched_roots.iter().enumerate() {
                            if relative_to_watched_root(path, root_entry).is_some() {
                                per_root[idx].needs_rescan = true;
                                matched_any = true;
                            }
                        }
                    }
                    if !matched_any {
                        for item in &mut per_root {
                            item.needs_rescan = true;
                        }
                    }
                }

                match event.kind {
                    EventKind::Access(_) => continue,
                    EventKind::Remove(_) => {
                        for path in &event.paths {
                            push_root_event_path(path, &watched_roots, &mut per_root, true, false);
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(rename_mode)) => match rename_mode {
                        RenameMode::From => {
                            for path in &event.paths {
                                push_root_event_path(
                                    path,
                                    &watched_roots,
                                    &mut per_root,
                                    true,
                                    false,
                                );
                            }
                        }
                        RenameMode::To => {
                            for path in &event.paths {
                                push_root_event_path(
                                    path,
                                    &watched_roots,
                                    &mut per_root,
                                    false,
                                    true,
                                );
                            }
                        }
                        RenameMode::Both => {
                            if let Some(from) = event.paths.first() {
                                push_root_event_path(
                                    from,
                                    &watched_roots,
                                    &mut per_root,
                                    true,
                                    false,
                                );
                            }
                            if let Some(to) = event.paths.get(1) {
                                push_root_event_path(
                                    to,
                                    &watched_roots,
                                    &mut per_root,
                                    false,
                                    true,
                                );
                            }
                        }
                        RenameMode::Any | RenameMode::Other => {
                            for path in &event.paths {
                                push_root_event_path(
                                    path,
                                    &watched_roots,
                                    &mut per_root,
                                    false,
                                    true,
                                );
                            }
                        }
                    },
                    EventKind::Create(create_kind) => {
                        let scan_if_dir = matches!(
                            create_kind,
                            CreateKind::Folder | CreateKind::Any | CreateKind::Other
                        );
                        for path in &event.paths {
                            push_root_event_path(
                                path,
                                &watched_roots,
                                &mut per_root,
                                false,
                                scan_if_dir,
                            );
                        }
                    }
                    EventKind::Modify(_) | EventKind::Any | EventKind::Other => {
                        for path in &event.paths {
                            push_root_event_path(path, &watched_roots, &mut per_root, false, false);
                        }
                    }
                }
            }
        }
    }

    let mut rescan_roots = Vec::new();
    let mut deltas = Vec::new();

    for (idx, pending_root) in per_root.into_iter().enumerate() {
        let entry = &watched_roots[idx];
        if pending_root.needs_rescan {
            state
                .watcher
                .set_root_needs_rescan(&entry.canonical_key, true);
            rescan_roots.push(entry.clone());
            continue;
        }
        if pending_root.removed.is_empty() && pending_root.upserts.is_empty() {
            continue;
        }
        if !entry.root_path.is_dir() {
            continue;
        }
        if let Some(delta) = build_root_delta(entry, pending_root) {
            deltas.push(delta);
        }
    }

    if !deltas.is_empty() {
        if let Err(error) = apply_watcher_deltas(state, deltas) {
            state.watcher.record_error(Some(error));
        }
    }

    for entry in rescan_roots {
        if entry.root_path.is_dir() {
            match refresh_root_state(state, &entry.root_path, DEFAULT_TIME_BUDGET_MS, false) {
                Ok(_) => {
                    state
                        .watcher
                        .set_root_needs_rescan(&entry.canonical_key, false);
                }
                Err(error) => {
                    state.watcher.record_error(Some(error));
                }
            }
        }
    }
}

fn push_root_event_path(
    event_path: &Path,
    watched_roots: &[WatchedRootEntry],
    per_root: &mut [PendingRootBatch],
    is_remove: bool,
    scan_if_dir: bool,
) {
    for (idx, root_entry) in watched_roots.iter().enumerate() {
        let Some(rel) = relative_to_watched_root(event_path, root_entry) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let stored_path = root_entry.root_path.join(&rel);
        if is_remove {
            per_root[idx].removed.push(stored_path);
        } else {
            if scan_if_dir {
                per_root[idx].dir_scans.insert(path_key(&stored_path));
            }
            per_root[idx].upserts.push(stored_path);
        }
    }
}

fn build_root_delta(entry: &WatchedRootEntry, pending: PendingRootBatch) -> Option<RootDelta> {
    let mut remove_keys = HashSet::new();
    let mut upserts: HashMap<String, (String, String, i64, i64)> = HashMap::new();

    for removed_path in pending.removed {
        if removed_path == entry.root_path {
            continue;
        }
        remove_keys.insert(path_key(&removed_path));
    }

    let mut seen_upserts = HashSet::new();
    for stored_path in pending.upserts {
        let key = path_key(&stored_path);
        if !seen_upserts.insert(key.clone()) {
            continue;
        }
        let Ok(rel) = stored_path.strip_prefix(&entry.root_path) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let depth = rel.components().count();
        if depth > DEFAULT_INDEX_MAX_DEPTH.saturating_add(1) {
            remove_keys.insert(key);
            continue;
        }

        let Ok(meta) = fs::symlink_metadata(&stored_path) else {
            remove_keys.insert(key);
            continue;
        };

        // Enforce the exact same directory exclusion rules (`SKIP_DIRS` +
        // case-insensitive `*.WebView2`) and SEC-05 (`is_sensitive_read_path_fast`
        // with symlink-aware check) before touching SQLite or `ArcSwap`.
        if watcher_rel_has_skipped_dir(rel, meta.is_dir()) {
            remove_keys.insert(key);
            continue;
        }
        let has_symlink =
            meta.file_type().is_symlink() || watcher_rel_has_symlink(&entry.root_path, rel);
        if is_sensitive_walk_path(
            &stored_path,
            has_symlink,
            &entry.root_path,
            &entry.canonical_root,
            entry.check_canonical_root,
        ) {
            remove_keys.insert(key);
            continue;
        }

        if has_symlink {
            remove_keys.insert(key);
            continue;
        }

        if meta.file_type().is_dir() {
            if pending.dir_scans.contains(&key) {
                let remaining_depth = DEFAULT_INDEX_MAX_DEPTH
                    .saturating_add(1)
                    .saturating_sub(depth);
                let walk = collect_walk_files(
                    &stored_path,
                    &entry.root_path,
                    &entry.canonical_root,
                    entry.check_canonical_root,
                    remaining_depth,
                    MAX_INDEX_FILES_PER_ROOT,
                    None,
                );
                for (file_path, name, mtime, size) in walk.scanned_files {
                    let file_key = path_key(Path::new(file_path.as_str()));
                    upserts.insert(file_key, (file_path, name, mtime, size));
                }
            }
            continue;
        }

        if meta.file_type().is_file() {
            let (mtime, size) = file_stamp(&meta);
            let name = stored_path
                .file_name()
                .map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_else(|| stored_path.to_string_lossy().into_owned());
            let path_str = stored_path.to_string_lossy().into_owned();
            upserts.insert(key, (path_str, name, mtime, size));
        }
    }

    for key in upserts.keys() {
        remove_keys.remove(key);
    }

    if remove_keys.is_empty() && upserts.is_empty() {
        None
    } else {
        Some(RootDelta {
            entry: entry.clone(),
            remove_keys,
            upserts,
        })
    }
}

fn apply_watcher_deltas(state: &IndexState, deltas: Vec<RootDelta>) -> Result<(), String> {
    if !state.db_path.is_file() {
        return Ok(());
    }

    let mut db = state
        .db
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ext_changed = db.external_data_changed();
    let connection = db.ensure_connection(&state.db_path)?;

    let mut next_snapshot = if !ext_changed {
        if let Some(prev) = state.snapshot.load_full() {
            (*prev).clone()
        } else {
            load_snapshot_from_conn(connection)?
        }
    } else {
        load_snapshot_from_conn(connection)?
    };

    let now = now_secs();
    let mut any_db_change = false;
    let transaction = connection.transaction().map_err(db_err)?;

    for delta in deltas {
        let root_name = delta.entry.stored_root;
        if !next_snapshot
            .roots
            .iter()
            .any(|meta| meta.root == root_name)
        {
            continue;
        }

        let existing_entries = next_snapshot
            .files_by_root
            .remove(&root_name)
            .unwrap_or_default();
        let mut by_key: HashMap<String, SnapshotEntry> = existing_entries
            .into_iter()
            .map(|entry| (entry.path_key.clone(), entry))
            .collect();

        let mut root_changed = false;

        if !delta.remove_keys.is_empty() {
            let to_delete: Vec<(String, String)> = by_key
                .iter()
                .filter(|(_, entry)| {
                    delta
                        .remove_keys
                        .iter()
                        .any(|rk| path_covers(rk, &entry.path_key))
                })
                .map(|(key, entry)| (key.clone(), entry.path.clone()))
                .collect();

            if !to_delete.is_empty() {
                let mut del_stmt = transaction
                    .prepare("DELETE FROM files WHERE path = ?1 AND root = ?2")
                    .map_err(db_err)?;
                for (key, old_path) in to_delete {
                    del_stmt
                        .execute(params![old_path.as_str(), root_name.as_str()])
                        .map_err(db_err)?;
                    by_key.remove(&key);
                    root_changed = true;
                }
            }
        }

        if !delta.upserts.is_empty() {
            let mut del_stmt = transaction
                .prepare("DELETE FROM files WHERE path = ?1 AND root = ?2")
                .map_err(db_err)?;
            let mut upsert_stmt = transaction
                .prepare(
                    r#"INSERT INTO files(path, root, name, mtime, size)
                       VALUES (?1, ?2, ?3, ?4, ?5)
                       ON CONFLICT(path) DO UPDATE SET
                           root = excluded.root,
                           name = excluded.name,
                           mtime = excluded.mtime,
                           size = excluded.size"#,
                )
                .map_err(db_err)?;

            for (key, (path_str, name, mtime, size)) in delta.upserts {
                if let Some(existing) = by_key.get(&key) {
                    if existing.path == path_str
                        && existing.mtime == Some(mtime)
                        && existing.size == Some(size)
                    {
                        continue;
                    }
                    if existing.path != path_str {
                        del_stmt
                            .execute(params![existing.path.as_str(), root_name.as_str()])
                            .map_err(db_err)?;
                    }
                }
                upsert_stmt
                    .execute(params![
                        path_str.as_str(),
                        root_name.as_str(),
                        name.as_str(),
                        mtime,
                        size
                    ])
                    .map_err(db_err)?;
                by_key.insert(
                    key.clone(),
                    SnapshotEntry {
                        path: path_str,
                        path_key: key,
                        root: root_name.clone(),
                        name,
                        mtime: Some(mtime),
                        size: Some(size),
                    },
                );
                root_changed = true;
            }
        }

        let new_count = by_key.len() as i64;
        next_snapshot
            .files_by_root
            .insert(root_name.clone(), by_key.into_values().collect());

        if root_changed {
            any_db_change = true;
            transaction
                .execute(
                    "UPDATE roots SET file_count = ?1, indexed_at = ?2 WHERE root = ?3",
                    params![new_count, now, root_name.as_str()],
                )
                .map_err(db_err)?;
            if let Some(meta) = next_snapshot
                .roots
                .iter_mut()
                .find(|meta| meta.root == root_name)
            {
                meta.file_count = new_count;
                meta.indexed_at = now;
            }
        }
    }

    if any_db_change {
        transaction.commit().map_err(db_err)?;
        store_snapshot(state, next_snapshot);
    } else {
        drop(transaction);
        if ext_changed {
            store_snapshot(state, next_snapshot);
        }
    }
    Ok(())
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn relative_to_watched_root(event_path: &Path, entry: &WatchedRootEntry) -> Option<PathBuf> {
    if let Ok(rel) = event_path.strip_prefix(&entry.canonical_root) {
        return Some(rel.to_path_buf());
    }
    if let Ok(rel) = event_path.strip_prefix(&entry.root_path) {
        return Some(rel.to_path_buf());
    }
    let event_plain = strip_verbatim_prefix(event_path);
    let canon_plain = strip_verbatim_prefix(&entry.canonical_root);
    if let Ok(rel) = event_plain.strip_prefix(&canon_plain) {
        return Some(rel.to_path_buf());
    }
    let root_plain = strip_verbatim_prefix(&entry.root_path);
    if let Ok(rel) = event_plain.strip_prefix(&root_plain) {
        return Some(rel.to_path_buf());
    }

    #[cfg(windows)]
    {
        let event_comps: Vec<std::ffi::OsString> = event_plain
            .components()
            .map(|component| component.as_os_str().to_os_string())
            .collect();
        for prefix in [&canon_plain, &root_plain] {
            let prefix_comps: Vec<std::ffi::OsString> = prefix
                .components()
                .map(|component| component.as_os_str().to_os_string())
                .collect();
            if event_comps.len() >= prefix_comps.len()
                && event_comps[..prefix_comps.len()]
                    .iter()
                    .zip(prefix_comps.iter())
                    .all(|(left, right)| {
                        left.to_string_lossy()
                            .eq_ignore_ascii_case(&right.to_string_lossy())
                    })
            {
                let mut rel = PathBuf::new();
                for component in &event_comps[prefix_comps.len()..] {
                    rel.push(component);
                }
                return Some(rel);
            }
        }
    }

    None
}

fn watcher_rel_has_skipped_dir(rel: &Path, is_existing_dir: bool) -> bool {
    if let Some(parent) = rel.parent() {
        for component in parent.components() {
            if let Component::Normal(name) = component {
                if should_skip_dir(&name.to_string_lossy()) {
                    return true;
                }
            }
        }
    }
    if is_existing_dir {
        if let Some(name) = rel.file_name() {
            if should_skip_dir(&name.to_string_lossy()) {
                return true;
            }
        }
    }
    false
}

fn watcher_rel_has_symlink(root_path: &Path, rel: &Path) -> bool {
    let mut current = root_path.to_path_buf();
    for component in rel.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(meta) if !meta.file_type().is_symlink() => {}
                _ => return true,
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Tool entry point
// ---------------------------------------------------------------------------

/// `fs_index` MCP tool implementation.
pub fn fs_index(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "" | "status" => {
            let index = FsIndex::from_env()?;
            let mut result = index.status()?;
            if let Some(object) = result.as_object_mut() {
                object.insert("action".to_string(), json!("status"));
            }
            Ok(result)
        }
        "refresh" => {
            if policy.read_only {
                return Err("server is in read-only mode".to_string());
            }
            let roots = roots_from_args(policy, args)?;
            let budget = clamp_time_budget(clamp_arg(
                args,
                "time_budget_ms",
                MIN_TIME_BUDGET_MS,
                MAX_TIME_BUDGET_MS,
                DEFAULT_TIME_BUDGET_MS,
            ));
            let background = bool_arg(args, "background");
            let index = FsIndex::from_env()?;
            let root_strings: Vec<String> = roots
                .iter()
                .map(|root| root.to_string_lossy().into_owned())
                .collect();

            if background {
                if BACKGROUND_RUNNING.swap(true, AtomicOrdering::SeqCst) {
                    return Ok(json!({
                        "ok": true,
                        "action": "refresh",
                        "started": false,
                        "bg_running": true,
                        "background": true,
                        "roots": root_strings,
                        "time_budget_ms": budget,
                        "note": "a background file-index refresh is already running",
                    }));
                }

                let db_path = index.db_path().to_path_buf();
                let thread_roots = roots.clone();
                let _worker = std::thread::spawn(move || {
                    struct Reset;
                    impl Drop for Reset {
                        fn drop(&mut self) {
                            BACKGROUND_RUNNING.store(false, AtomicOrdering::SeqCst);
                        }
                    }
                    let _reset = Reset;
                    if let Ok(worker) = FsIndex::open(db_path) {
                        let _ = worker.refresh_roots(&thread_roots, budget);
                    }
                });

                return Ok(json!({
                    "ok": true,
                    "action": "refresh",
                    "started": true,
                    "bg_running": true,
                    "background": true,
                    "roots": root_strings,
                    "time_budget_ms": budget,
                }));
            }

            let mut result = index.refresh_roots(&roots, budget)?;
            if let Some(object) = result.as_object_mut() {
                object.insert("background".to_string(), json!(false));
            }
            Ok(result)
        }
        "schedule" => {
            if policy.read_only {
                return Err("server is in read-only mode".to_string());
            }
            let every_sec = clamp_arg(args, "every_sec", 60, 86_400, DEFAULT_SCHEDULE_EVERY_SEC);
            let label = args
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "fs-index-refresh".to_string());
            let roots = roots_from_args(policy, args)?;
            let root_strings: Vec<String> = roots
                .iter()
                .map(|root| root.to_string_lossy().into_owned())
                .collect();
            let db_path = default_db_path().to_string_lossy().into_owned();

            Ok(json!({
                "ok": true,
                "action": "schedule",
                "stub": true,
                "scheduled": false,
                "background": bool_arg(args, "background"),
                "bg_running": BACKGROUND_RUNNING.load(AtomicOrdering::Relaxed),
                "roots": root_strings,
                "every_sec": every_sec,
                "label": label,
                "db_path": db_path,
                "note": "schedule stores metadata only; use action='refresh' to index now",
            }))
        }
        other => Err(format!(
            "unknown fs_index action '{other}'; expected status, refresh, or schedule"
        )),
    }
}

/// Query the default index (honouring `MESH_FS_INDEX_DB`).
pub fn query_index(
    root: &Path,
    pattern: &str,
    max_depth: Option<usize>,
    max_results: usize,
    report_stale: bool,
) -> Result<Option<Value>, String> {
    let index = FsIndex::from_env()?;
    index.query(root, pattern, max_depth, max_results, report_stale)
}

// ---------------------------------------------------------------------------
// Argument and path helpers
// ---------------------------------------------------------------------------

fn roots_from_args(policy: &NodePolicy, args: &Value) -> Result<Vec<PathBuf>, String> {
    let mut roots = Vec::new();
    match args.get("roots") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    let text = text.trim();
                    if !text.is_empty() {
                        roots.push(absolute_path(&policy.resolve_path_checked(text)?));
                    }
                }
            }
        }
        Some(Value::String(text)) => {
            let text = text.trim();
            if !text.is_empty() {
                roots.push(absolute_path(&policy.resolve_path_checked(text)?));
            }
        }
        _ => {}
    }

    if roots.is_empty() {
        roots.push(absolute_path(&policy.resolve_path_checked(".")?));
    }

    let mut seen = Vec::new();
    roots.retain(|root| {
        let key = path_key(root);
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
    Ok(roots)
}

fn numeric_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok())),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn clamp_arg(args: &Value, key: &str, low: i64, high: i64, default: i64) -> i64 {
    args.get(key)
        .and_then(numeric_i64)
        .unwrap_or(default)
        .clamp(low, high)
}

fn clamp_time_budget(value: i64) -> i64 {
    value.clamp(MIN_TIME_BUDGET_MS, MAX_TIME_BUDGET_MS)
}

fn bool_arg(args: &Value, key: &str) -> bool {
    match args.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn should_skip_dir(name: &str) -> bool {
    // Chromium/WebView2 user-data directories are named after the host
    // executable (`<App>.exe.WebView2`) and contain hundreds of cache files.
    // Match the suffix case-insensitively on every platform, matching
    // `fs_search`.
    if name.to_ascii_lowercase().ends_with(".webview2") {
        return true;
    }
    if cfg!(windows) {
        SKIP_DIRS.iter().any(|skip| name.eq_ignore_ascii_case(skip))
    } else {
        SKIP_DIRS.contains(&name)
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    crate::policy::normalize_lexically(&joined)
}

/// Case-normalised absolute path key used for all database comparisons.
fn path_key(path: &Path) -> String {
    let mut key = absolute_path(path).to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    if cfg!(windows) {
        key.make_ascii_lowercase();
    }
    key
}

fn path_covers(root_key: &str, base_key: &str) -> bool {
    if root_key == base_key {
        return true;
    }
    let root_key = root_key.trim_end_matches('/');
    if root_key.is_empty() {
        return base_key.starts_with('/');
    }
    base_key
        .strip_prefix(root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Glob matching and FTS token extraction
// ---------------------------------------------------------------------------

struct PatternMatcher {
    matcher: GlobMatcher,
    globstar_tail: Option<GlobMatcher>,
    path_mode: bool,
}

impl PatternMatcher {
    fn new(pattern: &str) -> Result<Self, String> {
        let normalized = normalize_pattern(pattern);
        let path_mode = normalized.contains('/') || normalized.contains("**");
        let matcher = compile_glob(&normalized)?;
        let globstar_tail = if path_mode {
            normalized
                .strip_prefix("**/")
                .filter(|tail| !tail.is_empty())
                .map(compile_glob)
                .transpose()?
        } else {
            None
        };

        Ok(Self {
            matcher,
            globstar_tail,
            path_mode,
        })
    }

    fn matches(&self, relative: &str, name: &str) -> bool {
        if self.path_mode {
            self.matcher.is_match(relative)
                || self
                    .globstar_tail
                    .as_ref()
                    .is_some_and(|tail| tail.is_match(relative))
        } else {
            self.matcher.is_match(name)
        }
    }
}

fn normalize_pattern(pattern: &str) -> String {
    let mut normalized = pattern.trim().replace('\\', "/");
    while normalized.starts_with("./") {
        normalized.drain(..2);
    }
    normalized
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, String> {
    let mut builder = GlobBuilder::new(pattern);
    builder.literal_separator(true);
    if cfg!(windows) {
        builder.case_insensitive(true);
    }
    let glob = builder
        .build()
        .map_err(|error| format!("invalid glob pattern '{pattern}': {error}"))?;
    Ok(glob.compile_matcher())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestEnv {
        dir: PathBuf,
        db: PathBuf,
        root: PathBuf,
    }

    impl TestEnv {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "rhm-fs-index-{label}-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create test directory");

            let root = dir.join("root");
            fs::create_dir_all(&root).expect("create indexed root");
            let db = dir.join("file_index.db");

            Self { dir, db, root }
        }

        fn index(&self) -> FsIndex {
            FsIndex::open(&self.db).expect("open isolated index")
        }

        fn write(&self, relative: &str) {
            write_file(&self.root, relative);
        }

        fn policy(&self) -> NodePolicy {
            NodePolicy {
                workspace: self.root.clone(),
                ..NodePolicy::default()
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let db_key = path_key(&self.db);
            let existing = {
                let guard = index_registry()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.get(&db_key).cloned()
            };
            if let Some(state) = existing {
                FsIndex { inner: state }.shutdown();
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn write_file(root: &Path, relative: &str) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent directory");
        }
        fs::write(&path, b"indexed test file").expect("write test file");
        path
    }

    fn result_names(result: &Value) -> Vec<String> {
        result["files"]
            .as_array()
            .expect("files array")
            .iter()
            .map(|value| {
                Path::new(value.as_str().expect("path string"))
                    .file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn tool_definition_exposes_the_documented_arguments() {
        let definitions = fs_index_tool_definitions();
        assert_eq!(definitions.len(), 1);
        let definition = &definitions[0];
        assert_eq!(definition.name, "fs_index");
        assert_eq!(definition.input_schema["type"], "object");
        assert_eq!(definition.input_schema["required"], json!(["action"]));

        let properties = definition.input_schema["properties"]
            .as_object()
            .expect("properties object");
        for key in [
            "action",
            "roots",
            "background",
            "time_budget_ms",
            "every_sec",
            "label",
        ] {
            assert!(properties.contains_key(key), "missing property {key}");
        }
        assert_eq!(
            properties["action"]["enum"],
            json!(["status", "refresh", "schedule"])
        );
        assert_eq!(properties["time_budget_ms"]["minimum"], 100);
        assert_eq!(properties["time_budget_ms"]["maximum"], 20000);
        assert_eq!(properties["background"]["default"], false);
    }

    #[test]
    fn refresh_indexes_files_and_status_reports_them() {
        let env = TestEnv::new("refresh");
        env.write("alpha.rs");
        env.write("beta.txt");
        env.write("nested/gamma.rs");
        // Skip dirs must not be indexed, matching the Python reference.
        env.write("node_modules/skipped.rs");

        let index = env.index();
        let refreshed = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");
        assert_eq!(refreshed["ok"], true);
        assert_eq!(refreshed["refreshed"], 1);
        assert_eq!(refreshed["file_count"], 3);
        assert_eq!(refreshed["partial"], false);
        let results = refreshed["results"].as_array().expect("results array");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[0]["file_count"], 3);

        let status = index.status().expect("status");
        assert_eq!(status["exists"], true);
        assert_eq!(status["has_fts5"], true);
        assert_eq!(status["total_files"], 3);
        assert_eq!(status["pruned_roots"], 0);

        let roots = status["roots"].as_array().expect("roots array");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["file_count"], 3);
        assert_eq!(roots[0]["partial"], false);
        assert_eq!(roots[0]["complete"], true);
        assert!(roots[0]["indexed_at"].as_i64().unwrap_or_default() > 0);
        assert!(roots[0]["elapsed_ms"].as_i64().unwrap_or(-1) >= 0);
    }

    #[test]
    fn refresh_does_not_index_sensitive_credentials_or_rhm_directories() {
        let env = TestEnv::new("sensitive");
        env.write("alpha.rs");
        env.write("nested/beta.txt");
        env.write(".mcp_token");
        env.write(".mcp_password_hash");
        env.write("orchestrator.json");
        env.write("remote-harness-mcp/gdrive_token.json");

        let index = env.index();
        let refreshed = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");
        assert_eq!(refreshed["ok"], true);
        assert_eq!(refreshed["file_count"], 2);
        assert_eq!(index.status().expect("status")["total_files"], 2);

        let result = index
            .query(&env.root, "**/*", None, 100, false)
            .expect("query")
            .expect("covered root");
        let mut names = result_names(&result);
        names.sort();
        assert_eq!(names, vec!["alpha.rs", "beta.txt"]);

        // A sensitive directory can never be refreshed as an explicit root.
        let sensitive_root = env.root.join("remote-harness-mcp");
        let error = index
            .refresh_root(&sensitive_root)
            .expect_err("sensitive root must be refused");
        assert!(error.contains("sensitive path"), "{error}");

        // Defense-in-depth: rows left behind by an older index version must
        // still be filtered out of query results.
        let connection = Connection::open(env.index().db_path()).expect("open db");
        let stored_root = env.root.to_string_lossy().into_owned();
        for (relative, name) in [
            (".mcp_token", ".mcp_token"),
            ("remote-harness-mcp/gdrive_token.json", "gdrive_token.json"),
        ] {
            let path = env.root.join(relative).to_string_lossy().into_owned();
            connection
                .execute(
                    "INSERT OR REPLACE INTO files(path, root, name) VALUES (?1, ?2, ?3)",
                    rusqlite::params![path, stored_root, name],
                )
                .expect("insert stale sensitive row");
        }
        drop(connection);

        let filtered = index
            .query(&env.root, "**/*", None, 100, false)
            .expect("query after stale rows")
            .expect("covered root");
        let mut names = result_names(&filtered);
        names.sort();
        assert_eq!(names, vec!["alpha.rs", "beta.txt"]);
    }

    #[test]
    fn fts_query_matches_basename_path_and_depth() {
        let env = TestEnv::new("query");
        env.write("alpha.rs");
        env.write("beta.txt");
        env.write("nested/gamma.rs");
        env.write("nested/deeper/delta.rs");

        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");

        let result = index
            .query(&env.root, "*.rs", None, 100, false)
            .expect("query")
            .expect("covered root");
        assert_eq!(result["stale"], false);
        assert_eq!(result["backend"], "sqlite_fts5");
        assert_eq!(result["count"], 3);
        assert_eq!(
            result_names(&result),
            vec!["alpha.rs", "delta.rs", "gamma.rs"]
        );

        let path_result = index
            .query(&env.root, "nested/*.rs", None, 100, false)
            .expect("path query")
            .expect("covered root");
        assert_eq!(result_names(&path_result), vec!["gamma.rs"]);

        let shallow = index
            .query(&env.root, "*.rs", Some(0), 100, false)
            .expect("depth query")
            .expect("covered root");
        assert_eq!(result_names(&shallow), vec!["alpha.rs"]);

        let limited = index
            .query(&env.root, "*.rs", None, 1, false)
            .expect("limited query")
            .expect("covered root");
        assert_eq!(limited["count"], 1);
        assert_eq!(limited["truncated"], true);

        let token_query = index
            .query(&env.root, "gamma*", None, 100, false)
            .expect("token query")
            .expect("covered root");
        assert_eq!(result_names(&token_query), vec!["gamma.rs"]);

        let none = index
            .query(&env.root, "*.pdf", None, 100, false)
            .expect("miss query")
            .expect("covered root");
        assert_eq!(none["count"], 0);

        // The FTS table itself must be populated, not merely the content table.
        let connection = Connection::open(env.index().db_path()).expect("open db");
        let hits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH 'alpha'",
                [],
                |row| row.get(0),
            )
            .expect("fts query");
        assert_eq!(hits, 1);
    }

    #[test]
    fn refresh_reports_a_missing_root_as_a_per_root_error() {
        let env = TestEnv::new("missing");
        let missing = env.dir.join("does-not-exist");
        let index = env.index();

        let refreshed = index
            .refresh_roots(std::slice::from_ref(&missing), 500)
            .expect("refresh result");
        assert_eq!(refreshed["ok"], false);
        let results = refreshed["results"].as_array().expect("results array");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], false);
        assert!(results[0]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()));

        // A failed refresh must not create an empty database.
        assert_eq!(index.status().expect("status")["exists"], false);
    }

    #[test]
    fn status_and_refresh_prune_roots_deleted_from_disk() {
        let env = TestEnv::new("prune");
        env.write("alpha.rs");

        let second_root = env.dir.join("second");
        fs::create_dir_all(&second_root).expect("create second root");
        write_file(&second_root, "keep.rs");

        let index = env.index();
        index
            .refresh_roots(&[env.root.clone(), second_root.clone()], 5_000)
            .expect("refresh both");
        assert_eq!(
            index.status().expect("initial status")["roots"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Deleting an indexed root must remove it from roots/files/files_fts.
        fs::remove_dir_all(&env.root).expect("delete indexed root");
        let status = index.status().expect("status after delete");
        assert_eq!(status["pruned_roots"], 1);
        assert_eq!(status["total_files"], 1);
        let roots = status["roots"].as_array().expect("roots array");
        assert_eq!(roots.len(), 1);
        let second_root_text = second_root.to_string_lossy().into_owned();
        assert_eq!(roots[0]["root"].as_str(), Some(second_root_text.as_str()));

        let connection = Connection::open(env.index().db_path()).expect("open db");
        let file_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .expect("count files");
        assert_eq!(file_rows, 1);
        let deleted_hits: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM files_fts WHERE files_fts MATCH 'alpha'",
                [],
                |row| row.get(0),
            )
            .expect("count deleted fts rows");
        assert_eq!(deleted_hits, 0);

        // A refresh of a different root must prune too (v0.7.6 behavior).
        let third_root = env.dir.join("third");
        fs::create_dir_all(&third_root).expect("create third root");
        write_file(&third_root, "third.rs");
        index
            .refresh_roots(&[second_root.clone(), third_root.clone()], 5_000)
            .expect("refresh with third");
        fs::remove_dir_all(&third_root).expect("delete third root");
        let refreshed = index
            .refresh_roots(std::slice::from_ref(&second_root), 5_000)
            .expect("refresh after delete");
        assert_eq!(refreshed["pruned_roots"], 1);
        assert_eq!(
            index.status().expect("final status")["roots"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn prune_missing_roots_keeps_snapshot_total_files_consistent() {
        let env = TestEnv::new("prune-total");
        env.write("alpha.rs");

        let second_root = env.dir.join("second");
        fs::create_dir_all(&second_root).expect("create second root");
        write_file(&second_root, "keep.rs");
        write_file(&second_root, "keep2.rs");

        let index = env.index();
        index
            .refresh_roots(&[env.root.clone(), second_root.clone()], 5_000)
            .expect("refresh both");
        assert_eq!(index.snapshot().expect("initial snapshot").total_files, 3);

        fs::remove_dir_all(&env.root).expect("delete indexed root");
        let pruned = index.prune_missing_roots().expect("prune missing roots");
        assert_eq!(pruned.len(), 1);
        assert_eq!(path_key(Path::new(&pruned[0])), path_key(&env.root));

        let snapshot = index.snapshot().expect("snapshot after prune");
        assert_eq!(snapshot.roots.len(), 1);
        assert_eq!(
            snapshot.total_files,
            snapshot.files_by_root.values().map(Vec::len).sum::<usize>()
        );
        assert_eq!(snapshot.total_files, 2);
        assert_eq!(index.status().expect("status")["total_files"], 2);
    }

    #[test]
    fn report_stale_returns_a_marker_instead_of_none() {
        let env = TestEnv::new("stale");
        env.write("alpha.rs");

        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");

        // Age the root well past the one-hour TTL.
        let connection = Connection::open(env.index().db_path()).expect("open db");
        connection
            .execute(
                "UPDATE roots SET indexed_at = ?1",
                rusqlite::params![now_secs() - DEFAULT_MAX_AGE_SEC - 3_600],
            )
            .expect("age root");
        drop(connection);

        let stale = index
            .query(&env.root, "*.rs", None, 100, true)
            .expect("stale query")
            .expect("stale marker");
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["indexed"], true);
        assert_eq!(stale["files"], json!([]));
        assert_eq!(stale["count"], 0);
        let root_text = env.root.to_string_lossy().into_owned();
        assert_eq!(stale["root"].as_str(), Some(root_text.as_str()));
        assert!(stale["age_sec"].as_i64().unwrap_or_default() >= DEFAULT_MAX_AGE_SEC);

        let not_reported = index
            .query(&env.root, "*.rs", None, 100, false)
            .expect("non-stale query");
        assert!(not_reported.is_none());
    }

    #[test]
    fn schedule_is_metadata_only() {
        let env = TestEnv::new("schedule");
        let policy = env.policy();
        let result = fs_index(
            &policy,
            &json!({
                "action": "schedule",
                "label": "nightly",
                "every_sec": 900,
                "roots": [env.root.to_string_lossy()],
            }),
        )
        .expect("schedule metadata");

        assert_eq!(result["ok"], true);
        assert_eq!(result["action"], "schedule");
        assert_eq!(result["stub"], true);
        assert_eq!(result["scheduled"], false);
        assert_eq!(result["every_sec"], 900);
        assert_eq!(result["label"], "nightly");
        let roots = result["roots"].as_array().expect("roots array");
        assert_eq!(roots.len(), 1);
    }

    #[test]
    fn default_db_path_honours_env_override_without_poisoning_the_cache() {
        let _guard = TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(FS_INDEX_DB_ENV);

        let first = std::env::temp_dir().join("rhm-default-db-first.db");
        std::env::set_var(FS_INDEX_DB_ENV, &first);
        assert_eq!(default_db_path(), first);

        // The fallback path is cached, but the environment override must be
        // re-read each call so tests/embeddings can redirect the index.
        let second = std::env::temp_dir().join("rhm-default-db-second.db");
        std::env::set_var(FS_INDEX_DB_ENV, &second);
        assert_eq!(default_db_path(), second);

        match previous {
            Some(value) => std::env::set_var(FS_INDEX_DB_ENV, value),
            None => std::env::remove_var(FS_INDEX_DB_ENV),
        }
    }

    #[test]
    fn path_coverage_respects_component_boundaries() {
        assert!(path_covers("/tmp/indexed", "/tmp/indexed"));
        assert!(path_covers("/tmp/indexed", "/tmp/indexed/nested/file.rs"));
        assert!(!path_covers("/tmp/indexed", "/tmp/indexed-other/file.rs"));
    }

    #[test]
    fn refresh_skips_dist_build_and_webview2_noise_directories() {
        let env = TestEnv::new("noise");
        env.write("root_hit.rs");
        for skipped in ["dist", "build", ".next", "out", "coverage"] {
            env.write(&format!("{skipped}/noise_hit.rs"));
        }
        env.write("rhm-desktop.exe.WebView2/cache_hit.rs");
        env.write("nested/App.EXE.WebView2/cache_hit.rs");

        // Direct helper assertions cover the case-insensitive WebView2 rule
        // without depending on filesystem case sensitivity.
        for name in [
            "dist",
            "build",
            ".next",
            "out",
            "coverage",
            "rhm-desktop.exe.WebView2",
            "app.EXE.webview2",
        ] {
            assert!(should_skip_dir(name), "expected {name} to be skipped");
        }
        for name in [
            "src",
            "builds",
            "outbox",
            "coverage-report",
            "webview2-tools",
        ] {
            assert!(!should_skip_dir(name), "expected {name} to stay indexed");
        }

        let index = env.index();
        let refreshed = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");
        assert_eq!(refreshed["ok"], true);
        assert_eq!(refreshed["file_count"], 1);

        let result = index
            .query(&env.root, "**/*", None, 100, false)
            .expect("query")
            .expect("covered root");
        assert_eq!(result_names(&result), vec!["root_hit.rs"]);
    }

    #[test]
    fn incremental_refresh_skips_unchanged_and_detects_modified_and_deleted_files() {
        let env = TestEnv::new("incremental");
        let alpha = write_file(&env.root, "alpha.rs");
        let beta = write_file(&env.root, "beta.rs");
        env.write("nested/gamma.rs");

        let index = env.index();
        let first = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("initial refresh");
        assert_eq!(first["file_count"], 3);
        assert_eq!(first["updated_files"], 3);
        assert_eq!(first["unchanged_files"], 0);
        assert_eq!(first["removed_files"], 0);

        // A second refresh with identical mtime/size must not rewrite rows.
        let second = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("unchanged refresh");
        assert_eq!(second["file_count"], 3);
        assert_eq!(second["updated_files"], 0);
        assert_eq!(second["unchanged_files"], 3);
        assert_eq!(second["removed_files"], 0);

        // Same byte size, newer mtime: still a modification.
        assert_eq!(fs::metadata(&alpha).expect("alpha metadata").len(), 17);
        fs::write(&alpha, b"modified content!").expect("rewrite alpha");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&alpha)
            .expect("open modified alpha");
        file.set_modified(SystemTime::now() + Duration::from_secs(10))
            .expect("advance alpha mtime");
        drop(file);

        let modified = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("modified refresh");
        assert_eq!(modified["file_count"], 3);
        assert_eq!(modified["updated_files"], 1);
        assert_eq!(modified["unchanged_files"], 2);
        assert_eq!(modified["removed_files"], 0);

        // Deleting a file prunes its content row (and therefore its FTS row).
        fs::remove_file(&beta).expect("delete beta");
        let pruned = index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("pruned refresh");
        assert_eq!(pruned["file_count"], 2);
        assert_eq!(pruned["updated_files"], 0);
        assert_eq!(pruned["unchanged_files"], 2);
        assert_eq!(pruned["removed_files"], 1);
        assert_eq!(pruned["pruned_files"], 1);

        let result = index
            .query(&env.root, "*.rs", None, 100, false)
            .expect("query after incremental refresh")
            .expect("covered root");
        let mut names = result_names(&result);
        names.sort();
        assert_eq!(names, vec!["alpha.rs", "gamma.rs"]);

        let connection = Connection::open(env.index().db_path()).expect("open db");
        let (mtime, size): (Option<i64>, Option<i64>) = connection
            .query_row(
                "SELECT mtime, size FROM files WHERE path = ?1",
                rusqlite::params![alpha.to_string_lossy().into_owned()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("indexed signature row");
        assert!(mtime.is_some(), "mtime must be stored");
        assert_eq!(size, Some(17));
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn snapshot_entry<'a>(snapshot: &'a IndexSnapshot, path: &Path) -> Option<&'a SnapshotEntry> {
        let key = path_key(path);
        snapshot
            .files_by_root
            .values()
            .flat_map(|entries| entries.iter())
            .find(|entry| entry.path_key == key)
    }

    #[test]
    fn arc_swap_snapshot_reflects_initial_refresh_and_live_watcher_crud() {
        let env = TestEnv::new("live-crud");
        env.write("initial.rs");

        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("initial refresh");

        let snap_initial = index.snapshot().expect("snapshot populated after refresh");
        let gen0 = snap_initial.generation;
        assert!(gen0 >= 1);
        assert_eq!(snap_initial.total_files, 1);
        assert!(snapshot_entry(&snap_initial, &env.root.join("initial.rs")).is_some());

        // 1. Live file creation.
        let created = write_file(&env.root, "created.rs");
        assert!(
            wait_until(Duration::from_secs(8), || {
                index.snapshot().is_some_and(|snap| {
                    snap.generation > gen0
                        && snap.total_files == 2
                        && snapshot_entry(&snap, &created).is_some()
                })
            }),
            "watcher did not index created.rs into ArcSwap snapshot in time"
        );
        let gen_after_create = index.snapshot().expect("snapshot after create").generation;

        let query_created = index
            .query(&env.root, "*.rs", None, 100, false)
            .expect("query after create")
            .expect("covered root");
        assert_eq!(
            result_names(&query_created),
            vec!["created.rs", "initial.rs"]
        );

        // 2. Live file modification (size + mtime change).
        fs::write(&created, b"updated live watcher file contents").expect("modify created.rs");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&created)
            .expect("open created.rs");
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .expect("bump created.rs mtime");
        drop(file);

        assert!(
            wait_until(Duration::from_secs(8), || {
                index.snapshot().is_some_and(|snap| {
                    snap.generation > gen_after_create
                        && snapshot_entry(&snap, &created)
                            .is_some_and(|entry| entry.size == Some(34))
                })
            }),
            "watcher did not update modified created.rs metadata in ArcSwap snapshot"
        );
        let gen_after_modify = index.snapshot().expect("snapshot after modify").generation;

        // 3. Live file rename.
        let renamed = env.root.join("renamed.rs");
        fs::rename(&created, &renamed).expect("rename created.rs to renamed.rs");
        assert!(
            wait_until(Duration::from_secs(8), || {
                index.snapshot().is_some_and(|snap| {
                    snap.generation > gen_after_modify
                        && snapshot_entry(&snap, &created).is_none()
                        && snapshot_entry(&snap, &renamed).is_some()
                })
            }),
            "watcher did not reflect file rename in ArcSwap snapshot"
        );
        let gen_after_rename = index.snapshot().expect("snapshot after rename").generation;

        // 4. Live file deletion.
        fs::remove_file(&renamed).expect("delete renamed.rs");
        assert!(
            wait_until(Duration::from_secs(8), || {
                index.snapshot().is_some_and(|snap| {
                    snap.generation > gen_after_rename
                        && snap.total_files == 1
                        && snapshot_entry(&snap, &renamed).is_none()
                })
            }),
            "watcher did not remove deleted renamed.rs from ArcSwap snapshot"
        );

        let query_deleted = index
            .query(&env.root, "*.rs", None, 100, false)
            .expect("query after delete")
            .expect("covered root");
        assert_eq!(result_names(&query_deleted), vec!["initial.rs"]);

        let connection = Connection::open(index.db_path()).expect("open db");
        let db_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .expect("count sqlite files");
        assert_eq!(db_count, 1);
    }

    #[test]
    fn watcher_enforces_sec05_and_skip_dirs_including_webview2() {
        let env = TestEnv::new("watcher-security");
        env.write("keep.rs");

        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("initial refresh");

        // Create sensitive SEC-05 targets and excluded directories while watching.
        env.write(".mcp_token");
        env.write(".mcp_password_hash");
        env.write("orchestrator.json");
        env.write("remote-harness-mcp/gdrive_token.json");
        env.write(".rhm-node/state.json");
        env.write("dist/bundle.js");
        env.write("build/app.js");
        env.write(".next/server.js");
        env.write("out/index.html");
        env.write("coverage/lcov.info");
        env.write("MyApp.exe.WebView2/EBWebView/cache.dat");
        env.write("nested/Host.EXE.webview2/cache.bin");
        env.write("node_modules/pkg/index.js");

        // Write a benign sentinel file after the excluded/sensitive files so we
        // can deterministically wait for the debounced watcher to flush.
        let sentinel = write_file(&env.root, "sentinel.rs");
        assert!(
            wait_until(Duration::from_secs(8), || {
                index
                    .snapshot()
                    .is_some_and(|snap| snapshot_entry(&snap, &sentinel).is_some())
            }),
            "watcher did not index sentinel.rs in time"
        );
        // Allow any trailing debounce batch from the burst to finish too.
        std::thread::sleep(Duration::from_millis(DEFAULT_WATCH_DEBOUNCE_MS + 150));

        let snap = index.snapshot().expect("snapshot");
        assert_eq!(snap.total_files, 2, "only keep.rs and sentinel.rs allowed");

        let result = index
            .query(&env.root, "**/*", None, 100, false)
            .expect("query")
            .expect("covered root");
        let mut names = result_names(&result);
        names.sort();
        assert_eq!(names, vec!["keep.rs", "sentinel.rs"]);

        let connection = Connection::open(index.db_path()).expect("open db");
        let db_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
            .expect("count sqlite files");
        assert_eq!(db_count, 2);

        // Verify directory exclusion and symlink-aware SEC-05 checks directly.
        assert!(watcher_rel_has_skipped_dir(
            Path::new("dist/bundle.js"),
            false
        ));
        assert!(watcher_rel_has_skipped_dir(
            Path::new("App.EXE.WebView2/Cache/data"),
            false
        ));
        assert!(!watcher_rel_has_skipped_dir(
            Path::new("src/main.rs"),
            false
        ));

        // If the OS allows creating symlinks without elevation, verify a
        // symlink pointing to a sensitive directory is blocked by the watcher
        // delta builder too.
        let symlink_path = env.root.join("innocent_link");
        let sensitive_target = env.root.join("remote-harness-mcp");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&sensitive_target, &symlink_path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&sensitive_target, &symlink_path).is_ok();
        #[cfg(not(any(unix, windows)))]
        let linked = false;
        if linked {
            let watched = index.inner.watcher.snapshot_roots();
            assert_eq!(watched.len(), 1);
            let mut pending = PendingRootBatch::default();
            pending.upserts.push(symlink_path.join("gdrive_token.json"));
            let delta = build_root_delta(&watched[0], pending);
            assert!(
                delta.as_ref().is_none_or(|d| d.upserts.is_empty()),
                "symlinked sensitive target must never produce an upsert delta"
            );
        }
    }

    #[test]
    fn watcher_rescan_or_error_marks_root_and_triggers_incremental_refresh() {
        let env = TestEnv::new("rescan");
        env.write("alpha.rs");

        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("initial refresh");

        let canonical_key = path_key(&crate::policy::canonicalize_lossy(&env.root));
        index
            .inner
            .watcher
            .set_root_needs_rescan(&canonical_key, true);
        let status_marked = index.status().expect("status while rescan pending");
        assert_eq!(status_marked["watchers"][0]["needs_rescan"], true);
        assert_eq!(status_marked["roots"][0]["needs_rescan"], true);

        // Write a file and simulate a notify Rescan / overflow error batch.
        let missed = write_file(&env.root, "missed_during_overflow.rs");
        let rescan_event = Event::new(EventKind::Any).set_flag(notify::event::Flag::Rescan);
        flush_watcher_batch(
            &index.inner,
            vec![
                Err(notify::Error::generic("simulated buffer overflow")),
                Ok(rescan_event),
            ],
        );

        let snap = index.snapshot().expect("snapshot after rescan");
        assert!(snapshot_entry(&snap, &missed).is_some());
        let status_cleared = index.status().expect("status after incremental refresh");
        assert_eq!(status_cleared["watchers"][0]["needs_rescan"], false);
        assert_eq!(status_cleared["roots"][0]["needs_rescan"], false);
        assert_eq!(status_cleared["total_files"], 2);
    }

    #[test]
    fn watcher_teardown_on_unwatch_and_drop_leaks_no_threads() {
        let env = TestEnv::new("teardown");
        env.write("alpha.rs");

        // 1. Explicit unwatch tears down the watcher and joins the worker thread.
        let index = env.index();
        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("initial refresh");
        assert!(index.is_watcher_thread_alive());
        assert_eq!(index.watched_roots().len(), 1);
        assert_eq!(index.status().expect("status")["watcher_active"], true);

        assert!(index.unwatch(&env.root).expect("unwatch root"));
        assert!(!index.is_watcher_thread_alive());
        assert!(index.watched_roots().is_empty());
        let status_after = index.status().expect("status after unwatch");
        assert_eq!(status_after["watcher_active"], false);
        assert_eq!(status_after["watched_root_count"], 0);

        // 2. Dropping an isolated FsIndex handle tears down the watcher and
        // joins the worker thread with no thread leaks.
        let iso_db = env.dir.join("isolated.db");
        let isolated = FsIndex::open_isolated(&iso_db).expect("open isolated");
        isolated
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh isolated");
        let alive_flag = {
            let guard = isolated
                .inner
                .watcher
                .inner
                .lock()
                .expect("lock watcher inner");
            assert!(guard.worker.is_some());
            Arc::clone(&guard.worker_alive)
        };
        assert!(alive_flag.load(AtomicOrdering::Acquire));

        drop(isolated);
        assert!(
            !alive_flag.load(AtomicOrdering::Acquire),
            "watcher thread must exit cleanly when handle drops"
        );
    }

    #[test]
    fn status_reports_watcher_and_snapshot_state_and_reuses_persistent_sqlite() {
        let env = TestEnv::new("status-live");
        env.write("alpha.rs");
        env.write("beta.rs");

        let index = env.index();
        let before = index.status().expect("status before refresh");
        assert_eq!(before["exists"], false);
        assert_eq!(before["watcher_active"], false);
        assert_eq!(before["watched_root_count"], 0);
        assert_eq!(before["snapshot_loaded"], false);
        assert_eq!(before["snapshot_generation"], 0);
        assert_eq!(before["snapshot_file_count"], 0);

        index
            .refresh_roots(std::slice::from_ref(&env.root), 5_000)
            .expect("refresh root");

        let policy = env.policy();
        let _guard = TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os(FS_INDEX_DB_ENV);
        std::env::set_var(FS_INDEX_DB_ENV, &env.db);
        let tool_status = fs_index(&policy, &json!({ "action": "status" }));
        match previous {
            Some(value) => std::env::set_var(FS_INDEX_DB_ENV, value),
            None => std::env::remove_var(FS_INDEX_DB_ENV),
        }
        let tool_status = tool_status.expect("tool status");

        assert_eq!(tool_status["exists"], true);
        assert_eq!(tool_status["watcher_active"], true);
        assert_eq!(tool_status["watched_root_count"], 1);
        assert_eq!(
            tool_status["watched_roots"],
            json!([env.root.to_string_lossy().into_owned()])
        );
        assert_eq!(tool_status["snapshot_loaded"], true);
        assert!(tool_status["snapshot_generation"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(tool_status["snapshot_file_count"], 2);
        assert_eq!(tool_status["snapshot"]["file_count"], 2);
        assert_eq!(tool_status["snapshot"]["root_count"], 1);
        assert_eq!(tool_status["roots"][0]["watched"], true);
        assert_eq!(tool_status["roots"][0]["needs_rescan"], false);

        // Verify persistent SQLite connection uses WAL mode and lock-free reads
        // do not churn snapshot generation.
        let gen_before_queries = tool_status["snapshot_generation"].as_u64().unwrap();
        let reopened = FsIndex::open(&env.db).expect("reopen shared handle");
        assert!(Arc::ptr_eq(&index.inner, &reopened.inner));
        let _ = reopened
            .query(&env.root, "*.rs", None, 50, false)
            .expect("query 1");
        let _ = reopened
            .query(&env.root, "alpha*", None, 50, false)
            .expect("query 2");
        assert_eq!(
            reopened.snapshot().expect("snapshot").generation,
            gen_before_queries
        );

        let journal_mode: String = {
            let mut db = reopened.inner.db.lock().expect("lock db");
            let conn = db.ensure_connection(reopened.db_path()).expect("conn");
            conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("journal_mode")
        };
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    }
}
