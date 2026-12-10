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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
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
// SQLite index
// ---------------------------------------------------------------------------

/// A handle to a file-index database.
#[derive(Debug, Clone)]
pub struct FsIndex {
    db_path: PathBuf,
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
    /// index opens a fresh connection per operation, so an in-memory database
    /// would not retain rows.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let db_path = path.as_ref().to_path_buf();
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

        Ok(Self { db_path })
    }

    /// Open the index at [`default_db_path`].
    pub fn from_env() -> Result<Self, String> {
        Self::open(default_db_path())
    }

    /// Path of the SQLite database backing this handle.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn connect(&self) -> Result<Connection, String> {
        if let Some(parent) = self
            .db_path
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

        let connection = Connection::open(&self.db_path).map_err(db_err)?;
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

    /// Remove roots that no longer exist on disk.
    ///
    /// The `files_fts` triggers remove the matching FTS rows. Returns the pruned
    /// root paths. This is called automatically by
    /// [`FsIndex::status`] and by refresh operations, matching the v0.7.6
    /// auto-prune behavior.
    pub fn prune_missing_roots(&self) -> Result<Vec<String>, String> {
        if !self.db_path.is_file() {
            return Ok(Vec::new());
        }
        let mut connection = self.connect()?;
        prune_conn(&mut connection)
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
        let pruned = if self.db_path.is_file() {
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
            match self.refresh_root_inner(root, per_root) {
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
            "db_path": self.db_path.to_string_lossy(),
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
        if self.db_path.is_file() {
            let _ = self.prune_missing_roots()?;
        }
        self.refresh_root_inner(root, budget)
    }

    fn refresh_root_inner(&self, root: &Path, budget: i64) -> Result<Value, String> {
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

        let pruned_dirs = Arc::new(AtomicUsize::new(0));
        let pruned_counter = Arc::clone(&pruned_dirs);
        // `absolute_path` only normalizes lexically (preserving the caller's
        // prefix in query results), so resolve the walk root once here.  Entries
        // below a symlinked/junctioned root can then be checked against their
        // canonical mapping without a per-entry canonicalization syscall.
        let canonical_root = crate::policy::canonicalize_lossy(&root);
        let check_canonical_root = canonical_root != root;
        let walk_root = root.clone();
        let walk_canonical_root = canonical_root.clone();

        let mut builder = WalkBuilder::new(&root);
        builder.standard_filters(false);
        builder.follow_links(false);
        builder.max_depth(Some(DEFAULT_INDEX_MAX_DEPTH.saturating_add(1)));
        builder.filter_entry(move |entry| {
            if entry.depth() == 0 {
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
            if Instant::now() >= deadline {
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

            if scanned_files.len() >= MAX_INDEX_FILES_PER_ROOT {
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
            if is_sensitive_walk_path(
                path,
                is_symlink,
                &root,
                &canonical_root,
                check_canonical_root,
            ) {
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

        let file_count = scanned_files.len();
        let elapsed_ms = started.elapsed().as_millis() as i64;
        let indexed_at = now_secs();

        let mut connection = self.connect()?;
        let stored_root = existing_root(&connection, &root_key)?.unwrap_or(root_text);
        let existing = load_root_signatures(&connection, &stored_root)?;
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
            for (path, name, mtime, size) in &scanned_files {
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
        if !partial {
            let scanned: HashSet<&str> = scanned_files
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
                    partial as i64
                ],
            )
            .map_err(db_err)?;
        // The files_fts triggers keep the external-content FTS table in sync
        // with these content rows; a full rebuild here would be redundant.
        transaction.commit().map_err(db_err)?;

        Ok(json!({
            "ok": true,
            "root": stored_root,
            "file_count": file_count,
            "updated_files": updated_files,
            "unchanged_files": unchanged_files,
            "removed_files": removed_files,
            "pruned_files": removed_files,
            "scanned_dirs": scanned_dirs,
            "pruned_dirs": pruned_dirs.load(AtomicOrdering::Relaxed),
            "partial": partial,
            "elapsed_ms": elapsed_ms,
            "time_budget_ms": budget,
        }))
    }

    /// Report the index state, pruning roots that no longer exist first.
    pub fn status(&self) -> Result<Value, String> {
        if !self.db_path.is_file() {
            return Ok(json!({
                "db_path": self.db_path.to_string_lossy(),
                "exists": false,
                "has_fts5": true,
                "bg_running": BACKGROUND_RUNNING.load(AtomicOrdering::Relaxed),
                "total_files": 0,
                "pruned_roots": 0,
                "pruned": [],
                "roots": [],
            }));
        }

        let mut connection = self.connect()?;
        let pruned = prune_conn(&mut connection)?;
        let now = now_secs();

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
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(db_err)?;

        let mut roots = Vec::new();
        let mut total_files: i64 = 0;
        for row in rows {
            let (root, indexed_at, file_count, elapsed_ms, partial) = row.map_err(db_err)?;
            total_files += file_count;
            roots.push(json!({
                "root": root,
                "indexed_at": indexed_at,
                "age_sec": (now - indexed_at).max(0),
                "file_count": file_count,
                "elapsed_ms": elapsed_ms,
                "partial": partial != 0,
                "complete": partial == 0,
            }));
        }

        let pruned_count = pruned.len();
        Ok(json!({
            "db_path": self.db_path.to_string_lossy(),
            "exists": self.db_path.is_file(),
            "has_fts5": true,
            "bg_running": BACKGROUND_RUNNING.load(AtomicOrdering::Relaxed),
            "total_files": total_files,
            "pruned_roots": pruned_count,
            "pruned": pruned,
            "roots": roots,
        }))
    }

    /// Query an indexed root.  Returns `None` when the root is not covered.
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
        if !self.db_path.is_file() {
            return Ok(None);
        }

        let base = absolute_path(root);
        // One connection serves coverage lookup, candidate loading and every
        // fallback query below.  Opening SQLite (and re-running the schema
        // bootstrap) once per query was measurable on large indexes.
        let connection = self.connect()?;
        let coverage = coverage_info(&connection, &base, DEFAULT_MAX_AGE_SEC)?;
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

        // Tokens inside alternation/bracket groups must not narrow the FTS
        // pre-filter: `*.{rs,toml}` would otherwise require both extensions.
        let tokens = if pattern_text
            .chars()
            .any(|character| matches!(character, '{' | '}' | '[' | ']' | ',' | '|'))
        {
            Vec::new()
        } else {
            fts_tokens(pattern_text)
        };
        let mut candidates = if tokens.is_empty() {
            load_root_paths(&connection, covering_root)?
        } else {
            let expression = tokens
                .iter()
                .map(|token| format!("\"{token}\"*"))
                .collect::<Vec<_>>()
                .join(" AND ");
            match load_fts_paths(&connection, &expression, covering_root) {
                Ok(paths) => paths,
                // Fall back to the content table if the FTS expression trips.
                Err(_) => load_root_paths(&connection, covering_root)?,
            }
        };

        // A conservative FTS prefilter can miss a path when a token boundary
        // does not line up with SQLite's unicode61 tokenizer.  Falling back when
        // it produced no candidates keeps query results correct without giving
        // up FTS for the common case.
        if !tokens.is_empty() && candidates.is_empty() {
            candidates = load_root_paths(&connection, covering_root)?;
        }

        let mut matched = Vec::new();
        for path in candidates {
            // Defense-in-depth: an index built by an older version may still
            // contain sensitive rows, so never surface them from a query.
            if crate::policy::is_sensitive_read_path(Path::new(path.as_str())) {
                continue;
            }
            let candidate_key = path_key(Path::new(path.as_str()));
            let relative = if candidate_key == base_key {
                Path::new(path.as_str())
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| candidate_key.clone())
            } else if let Some(relative) = candidate_key.strip_prefix(base_prefix.as_str()) {
                relative.to_string()
            } else {
                continue;
            };

            if max_depth.is_some_and(|limit| relative.matches('/').count() > limit) {
                continue;
            }

            let name = Path::new(path.as_str())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            if !matcher.matches(&relative, &name) {
                continue;
            }
            matched.push(path);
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
}

fn coverage_info(
    connection: &Connection,
    base: &Path,
    max_age_sec: i64,
) -> Result<Coverage, String> {
    let base_key = path_key(base);
    let now = now_secs();
    let mut statement = connection
        .prepare("SELECT root, indexed_at, partial FROM roots ORDER BY indexed_at DESC")
        .map_err(db_err)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(db_err)?;

    let mut stale: Option<(String, i64, bool)> = None;
    for row in rows {
        let (root, indexed_at, partial) = row.map_err(db_err)?;
        let root_key = path_key(Path::new(root.as_str()));
        if !path_covers(&root_key, &base_key) {
            continue;
        }
        let age_sec = (now - indexed_at).max(0);
        if max_age_sec <= 0 || age_sec <= max_age_sec {
            return Ok(Coverage {
                covered: true,
                fresh: true,
                stale: false,
                root: Some(root),
                age_sec,
                partial: partial != 0,
            });
        }
        if stale.is_none() {
            stale = Some((root, age_sec, partial != 0));
        }
    }

    if let Some((root, age_sec, partial)) = stale {
        return Ok(Coverage {
            covered: true,
            fresh: false,
            stale: true,
            root: Some(root),
            age_sec,
            partial,
        });
    }

    Ok(Coverage {
        covered: false,
        fresh: false,
        stale: false,
        root: None,
        age_sec: 0,
        partial: false,
    })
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

fn load_root_paths(connection: &Connection, root: &str) -> Result<Vec<String>, String> {
    let mut statement = connection
        .prepare("SELECT path FROM files WHERE root = ?1")
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![root], |row| row.get::<_, String>(0))
        .map_err(db_err)?;
    let mut paths = Vec::new();
    for row in rows {
        paths.push(row.map_err(db_err)?);
    }
    Ok(paths)
}

fn load_fts_paths(
    connection: &Connection,
    expression: &str,
    root: &str,
) -> Result<Vec<String>, String> {
    let mut statement = connection
        .prepare(
            r#"SELECT f.path FROM files f
               JOIN files_fts ON files_fts.rowid = f.rowid
               WHERE files_fts MATCH ?1 AND f.root = ?2"#,
        )
        .map_err(db_err)?;
    let rows = statement
        .query_map(params![expression, root], |row| row.get::<_, String>(0))
        .map_err(db_err)?;
    let mut paths = Vec::new();
    for row in rows {
        paths.push(row.map_err(db_err)?);
    }
    Ok(paths)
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

/// Extract at most four literal tokens from a glob for an FTS5 pre-filter.
///
/// Only contiguous alphanumeric runs not preceded by a glob wildcard are used:
/// a token attached to `*`/`?` might be a suffix rather than a token prefix.
fn fts_tokens(pattern: &str) -> Vec<String> {
    let characters: Vec<char> = pattern.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut index = 0usize;

    while index < characters.len() {
        if !characters[index].is_alphanumeric() {
            index += 1;
            continue;
        }

        let start = index;
        while index < characters.len() && characters[index].is_alphanumeric() {
            index += 1;
        }

        let wildcard_before = start > 0 && matches!(characters[start - 1], '*' | '?' | '[' | ']');
        let token: String = characters[start..index].iter().collect();
        if !wildcard_before
            && token.chars().count() >= 2
            && !tokens
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(token.as_str()))
        {
            tokens.push(token.to_ascii_lowercase());
            if tokens.len() >= 4 {
                break;
            }
        }
    }

    tokens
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
}
