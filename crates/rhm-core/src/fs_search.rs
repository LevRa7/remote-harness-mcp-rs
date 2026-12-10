//! Time-budgeted filesystem search tools: `glob_find` and `grep_search`.
//!
//! Both tools deliberately avoid unbounded recursive scans: directories in
//! [`SKIP_DIRS_DEFAULT`] are pruned before descent, a hard wall-clock budget is
//! enforced on every traversal, and grep skips binary/oversized files.

#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobMatcher};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::WalkState;
use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// Hard ceiling for `glob_find` result sets.
pub const GLOB_MAX_RESULTS: usize = 10_000;
/// Default `glob_find` result cap (overridable via `max_results`).
pub const GLOB_DEFAULT_MAX_RESULTS: usize = 200;
/// Default wall-clock budget for both search tools.
pub const DEFAULT_TIME_BUDGET_MS: i64 = 12_000;
/// Smallest accepted `time_budget_ms`.
pub const MIN_TIME_BUDGET_MS: i64 = 50;
/// Largest accepted `time_budget_ms`.
pub const MAX_TIME_BUDGET_MS: i64 = 20_000;
/// Default `grep_search` match/line cap.
pub const GREP_DEFAULT_LIMIT: usize = 200;
/// Largest accepted `grep_search` limit.
pub const GREP_MAX_LIMIT: usize = 1_000;
/// Largest accepted `grep_search` context size.
pub const GREP_MAX_CONTEXT: usize = 20;
/// Files larger than this are skipped by `grep_search` (2 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Directories pruned before descending unless `include_ignored=true`.
pub const SKIP_DIRS_DEFAULT: &[&str] = &[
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

/// Tool definitions for `glob_find` and `grep_search`.
pub fn search_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "glob_find",
            description: "Find files by glob with directory pruning and a hard time budget; sensitive credential/config paths are skipped.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern, e.g. \"**/*.rs\" or \"*.toml\"."
                    },
                    "path": { "type": "string" },
                    "max_depth": { "type": "integer", "minimum": 0, "maximum": 64 },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10000,
                        "default": 200
                    },
                    "include_ignored": { "type": "boolean", "default": false },
                    "time_budget_ms": {
                        "type": "integer",
                        "minimum": 50,
                        "maximum": 20000,
                        "default": 12000
                    },
                    "use_index": {
                        "type": "string",
                        "enum": ["auto", "only", "off"],
                        "default": "auto"
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "grep_search",
            description: "Search file contents; compact (path:line: text) or structured JSON; sensitive credential/config paths are skipped.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                    "glob": { "type": "string" },
                    "ignore_case": { "type": "boolean", "default": false },
                    "fixed": { "type": "boolean", "default": false },
                    "context": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 20,
                        "default": 0
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 200
                    },
                    "max_depth": { "type": "integer", "minimum": 0, "maximum": 64 },
                    "include_ignored": { "type": "boolean", "default": false },
                    "format": {
                        "type": "string",
                        "enum": ["compact", "json"],
                        "default": "compact"
                    },
                    "time_budget_ms": {
                        "type": "integer",
                        "minimum": 50,
                        "maximum": 20000,
                        "default": 12000
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// Shared arguments / traversal helpers
// ---------------------------------------------------------------------------

fn required_pattern(args: &Value) -> Result<String, String> {
    match args.get("pattern").and_then(Value::as_str) {
        Some(pattern) if !pattern.trim().is_empty() => Ok(pattern.to_string()),
        _ => Err("pattern is required and must be a non-empty string".to_string()),
    }
}

fn resolve_base(policy: &NodePolicy, args: &Value) -> Result<PathBuf, String> {
    match args.get("path").and_then(Value::as_str) {
        Some(path) if !path.trim().is_empty() => policy.resolve_path_checked(path),
        _ => policy.resolve_path_checked("."),
    }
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

fn optional_depth(args: &Value) -> Option<usize> {
    match args.get("max_depth") {
        None | Some(Value::Null) => None,
        Some(value) => numeric_i64(value).map(|depth| depth.clamp(0, 64) as usize),
    }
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

/// Parse `use_index`, accepting only the documented auto/only/off modes.
fn parse_use_index(args: &Value) -> Result<&'static str, String> {
    match args.get("use_index") {
        None | Some(Value::Null) => Ok("auto"),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok("auto"),
            "only" => Ok("only"),
            "off" => Ok("off"),
            other => Err(format!(
                "use_index must be one of [\"auto\", \"only\", \"off\"] (got '{other}')"
            )),
        },
        Some(_) => Err("use_index must be a string".to_string()),
    }
}

fn should_skip_dir(name: &str) -> bool {
    // Chromium/WebView2 user-data directories are named after the host
    // executable (`<App>.exe.WebView2`) and contain thousands of cache files.
    if name.to_ascii_lowercase().ends_with(".webview2") {
        return true;
    }
    if cfg!(windows) {
        SKIP_DIRS_DEFAULT
            .iter()
            .any(|skip| name.eq_ignore_ascii_case(skip))
    } else {
        SKIP_DIRS_DEFAULT.contains(&name)
    }
}

/// Build a walker that never consults `.gitignore`/`.ignore`/hidden filters:
/// the Python reference only prunes [`SKIP_DIRS_DEFAULT`], and doing the same
/// keeps `include_ignored` meaning "show those directories" rather than
/// silently changing ignore-file semantics.
///
/// SEC-05 filtering is unconditional: sensitive credential/config directories
/// (`.ssh`, `.aws`, `.dsh`, `.gnupg`, `.kube`, RemoteHarnessMCP/`.tsnet-state`)
/// are pruned without descending, and sensitive files (`.mcp_token`,
/// `.mcp_password_hash`, `orchestrator.json`) are never returned or searched,
/// even when `include_ignored=true`. The search root itself was already vetted
/// by `resolve_base` -> `resolve_path_checked`.
fn build_walker(
    base: &Path,
    include_ignored: bool,
    max_depth: Option<usize>,
) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(base);
    builder.standard_filters(false);
    builder.follow_links(false);

    // `ignore` counts the root at depth 0 and files directly inside it at
    // depth 1; Python-style `max_depth` counts directories below the root.
    if let Some(depth) = max_depth {
        builder.max_depth(Some(depth.saturating_add(1)));
    }

    // `resolve_base` returns lexical normalization rather than canonicalizing
    // the walk root (preserving caller-visible prefixes in results). Resolve
    // `base` once here so entries visited under a symlinked/junctioned walk
    // root or ancestor still check their canonical path without per-entry
    // syscalls.
    let base_owned = base.to_path_buf();
    let canonical_base = crate::policy::canonicalize_lossy(base);
    let check_canonical_base = canonical_base != base_owned;

    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let path = entry.path();
        // Prune sensitive entries (directories and files) before they can be
        // returned by glob_find or opened by grep_search. This is independent
        // of `include_ignored` and silently skips instead of failing the walk.
        // Because `follow_links(false)` never descends through a symlinked
        // directory, ordinary entries only need the lexical/component check on
        // both the visible path and its canonical-base mapping. Symlink and
        // unknown-type entries fail closed and are canonicalized so a link
        // named innocuously cannot point glob/grep at a credential directory.
        let is_symlink = entry
            .file_type()
            .map_or(true, |file_type| file_type.is_symlink());
        if crate::policy::is_sensitive_read_path_fast(path, is_symlink) {
            return false;
        }
        if check_canonical_base {
            if let Ok(rel) = path.strip_prefix(&base_owned) {
                let canonical_path = canonical_base.join(rel);
                if crate::policy::is_sensitive_read_path_fast(&canonical_path, is_symlink) {
                    return false;
                }
            }
        }
        if include_ignored {
            return true;
        }
        // `file_type()` comes from the directory entry the walker already
        // read, so pruning does not cost an extra stat per entry.
        if !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir())
        {
            return true;
        }
        let name = entry
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        !should_skip_dir(&name)
    });

    builder
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Path relative to `base`, always using forward slashes. When `path` is
/// `base` itself (searching a single file) the file name is used.
fn relative_slash_path(base: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(base).ok();
    let text = match relative {
        Some(relative) if !relative.as_os_str().is_empty() => {
            relative.to_string_lossy().into_owned()
        }
        _ => file_name_string(path),
    };
    text.replace('\\', "/")
}

// ---------------------------------------------------------------------------
// Glob matching
// ---------------------------------------------------------------------------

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

fn implied_directory_depth(pattern: &str) -> Option<usize> {
    let parts: Vec<&str> = pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"**") {
        None
    } else {
        Some(parts.len().saturating_sub(1))
    }
}

struct GlobPattern {
    matcher: GlobMatcher,
    /// Matcher for the pattern after a leading `**/`, so `**/*.rs` still
    /// matches files at the search root (zero directories).
    globstar_tail: Option<GlobMatcher>,
    path_mode: bool,
    implied_depth: Option<usize>,
}

impl GlobPattern {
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
        let implied_depth = if path_mode {
            implied_directory_depth(&normalized)
        } else {
            None
        };

        Ok(Self {
            matcher,
            globstar_tail,
            path_mode,
            implied_depth,
        })
    }

    fn is_match(&self, base: &Path, path: &Path) -> bool {
        if self.path_mode {
            let relative = relative_slash_path(base, path);
            if self.matcher.is_match(relative.as_str()) {
                return true;
            }
            self.globstar_tail
                .as_ref()
                .is_some_and(|tail| tail.is_match(relative.as_str()))
        } else {
            self.matcher.is_match(file_name_string(path))
        }
    }
}

// ---------------------------------------------------------------------------
// glob_find
// ---------------------------------------------------------------------------

/// `glob_find` MCP tool implementation.
pub fn glob_find(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let pattern_text = required_pattern(args)?;
    let base = resolve_base(policy, args)?;
    if !base.exists() {
        return Err(format!("Path not found: {}", base.display()));
    }

    let pattern = GlobPattern::new(&pattern_text)?;
    let use_index = parse_use_index(args)?;
    let include_ignored = bool_arg(args, "include_ignored");
    let requested_depth = optional_depth(args);
    let effective_depth = match (requested_depth, pattern.implied_depth) {
        (Some(requested), Some(implied)) => Some(requested.min(implied)),
        (requested, implied) => requested.or(implied),
    };
    let max_results = clamp_arg(
        args,
        "max_results",
        1,
        GLOB_MAX_RESULTS as i64,
        GLOB_DEFAULT_MAX_RESULTS as i64,
    ) as usize;

    // v0.7.6 index wiring: `only` never falls back to a live scan, `auto`
    // falls back whenever the index cannot answer, and `off` always walks.
    if use_index == "only" {
        let indexed =
            crate::fs_index::query_index(&base, &pattern_text, effective_depth, max_results, true)?;
        return Ok(match indexed {
            Some(value) => value,
            None => json!({
                "files": [],
                "count": 0,
                "backend": "fts5",
                "indexed": false,
            }),
        });
    }
    if use_index == "auto" && !include_ignored {
        if let Ok(Some(value)) =
            crate::fs_index::query_index(&base, &pattern_text, effective_depth, max_results, false)
        {
            return Ok(value);
        }
    }

    let budget_ms = clamp_arg(
        args,
        "time_budget_ms",
        MIN_TIME_BUDGET_MS,
        MAX_TIME_BUDGET_MS,
        DEFAULT_TIME_BUDGET_MS,
    );
    let deadline = started + Duration::from_millis(budget_ms as u64);

    // Walk in parallel, then sort before applying the caller's limit.  The
    // walker visits directories concurrently, so collecting and sorting the
    // candidate set (bounded by the documented GLOB_MAX_RESULTS ceiling) is
    // what keeps the returned slice deterministic.
    let collected = Mutex::new(Vec::<String>::new());
    let overflow = AtomicBool::new(false);
    let partial_flag = AtomicBool::new(false);
    let stop_now = AtomicBool::new(false);
    let threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(2, 8);

    let mut walker = build_walker(&base, include_ignored, effective_depth);
    walker.threads(threads);
    walker.build_parallel().run(|| {
        let collected = &collected;
        let overflow = &overflow;
        let partial_flag = &partial_flag;
        let stop_now = &stop_now;
        let pattern = &pattern;
        let base = &base;

        Box::new(move |entry| {
            if stop_now.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            if Instant::now() >= deadline {
                partial_flag.store(true, Ordering::Relaxed);
                stop_now.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            // Use the walker-provided file type instead of an extra stat.
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                return WalkState::Continue;
            }
            let path = entry.path();
            if !pattern.is_match(base, path) {
                return WalkState::Continue;
            }

            let mut files = match collected.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if files.len() >= GLOB_MAX_RESULTS {
                overflow.store(true, Ordering::Relaxed);
                stop_now.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            files.push(path.to_string_lossy().into_owned());
            WalkState::Continue
        })
    });

    let mut files = collected
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    files.sort();
    files.dedup();
    let truncated = overflow.load(Ordering::Relaxed) || files.len() > max_results;
    files.truncate(max_results);
    let partial = partial_flag.load(Ordering::Relaxed);
    let count = files.len();
    Ok(json!({
        "files": files,
        "count": count,
        "truncated": truncated,
        "partial": partial,
        "backend": "ignore",
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

// ---------------------------------------------------------------------------
// grep_search
// ---------------------------------------------------------------------------

/// One emitted grep line (matched line or a context line).
struct RawMatch {
    path: PathBuf,
    line: u64,
    text: String,
}

#[derive(Default)]
struct GrepState {
    matches: Vec<RawMatch>,
    truncated: bool,
}

struct GrepSink<'a> {
    path: &'a Path,
    local_matches: Vec<RawMatch>,
    remaining_limit: usize,
    last_line: u64,
    saw_binary: bool,
    hit_limit: bool,
}

impl GrepSink<'_> {
    fn record(&mut self, line: Option<u64>, bytes: &[u8]) -> Result<bool, std::io::Error> {
        let line = line.unwrap_or(0);
        // Context blocks can overlap; searcher normally merges them, but keep
        // the output free of duplicate lines either way.
        if line != 0 && line <= self.last_line {
            return Ok(true);
        }
        if self.local_matches.len() >= self.remaining_limit {
            self.hit_limit = true;
            return Ok(false);
        }
        if line != 0 {
            self.last_line = line;
        }
        let text = String::from_utf8_lossy(bytes)
            .trim_end_matches(['\n', '\r'])
            .to_string();
        self.local_matches.push(RawMatch {
            path: self.path.to_path_buf(),
            line,
            text,
        });
        Ok(true)
    }
}

impl Sink for GrepSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        self.record(mat.line_number(), mat.bytes())
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        context: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        self.record(context.line_number(), context.bytes())
    }

    fn binary_data(
        &mut self,
        _searcher: &Searcher,
        _binary_byte_offset: u64,
    ) -> Result<bool, Self::Error> {
        // Discard any matches collected before the NUL byte and stop scanning this file.
        self.saw_binary = true;
        self.local_matches.clear();
        Ok(false)
    }
}

/// `grep_search` MCP tool implementation.
pub fn grep_search(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let pattern_text = required_pattern(args)?;
    let base = resolve_base(policy, args)?;
    if !base.exists() {
        return Err(format!("Path not found: {}", base.display()));
    }

    let limit = clamp_arg(
        args,
        "limit",
        1,
        GREP_MAX_LIMIT as i64,
        GREP_DEFAULT_LIMIT as i64,
    ) as usize;
    let context_lines = clamp_arg(args, "context", 0, GREP_MAX_CONTEXT as i64, 0) as usize;
    let budget_ms = clamp_arg(
        args,
        "time_budget_ms",
        MIN_TIME_BUDGET_MS,
        MAX_TIME_BUDGET_MS,
        DEFAULT_TIME_BUDGET_MS,
    );
    let deadline = started + Duration::from_millis(budget_ms as u64);

    let ignore_case = bool_arg(args, "ignore_case");
    let fixed = bool_arg(args, "fixed");
    let include_ignored = bool_arg(args, "include_ignored");
    let max_depth = optional_depth(args);

    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("compact")
        .trim()
        .to_ascii_lowercase();
    let format = if format == "json" { "json" } else { "compact" };

    let glob_filter = match args.get("glob") {
        None | Some(Value::Null) => None,
        Some(Value::String(glob)) if !glob.trim().is_empty() => Some(GlobPattern::new(glob)?),
        Some(Value::String(_)) => None,
        Some(_) => return Err("glob must be a string".to_string()),
    };

    let mut matcher_builder = grep_regex::RegexMatcherBuilder::new();
    matcher_builder
        .case_insensitive(ignore_case)
        .fixed_strings(fixed)
        .line_terminator(Some(b'\n'));
    let matcher = matcher_builder
        .build(&pattern_text)
        .map_err(|error| format!("invalid regular expression: {error}"))?;

    let shared_state = Mutex::new(GrepState::default());
    let match_count = AtomicUsize::new(0);
    let stop_now = AtomicBool::new(false);
    let partial_flag = AtomicBool::new(false);
    let threads = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(2, 8);

    let mut walker_builder = build_walker(&base, include_ignored, max_depth);
    walker_builder.threads(threads);
    walker_builder.build_parallel().run(|| {
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .before_context(context_lines)
            .after_context(context_lines)
            .binary_detection(BinaryDetection::quit(0))
            .build();
        let matcher = &matcher;
        let base_ref = &base;
        let glob_filter = &glob_filter;
        let shared_state = &shared_state;
        let match_count = &match_count;
        let stop_now = &stop_now;
        let partial_flag = &partial_flag;

        Box::new(move |entry| {
            if stop_now.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            if Instant::now() >= deadline {
                partial_flag.store(true, Ordering::Relaxed);
                stop_now.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.path();
            if let Some(filter) = glob_filter {
                if !filter.is_match(base_ref, path) {
                    return WalkState::Continue;
                }
            }
            let skip = entry
                .metadata()
                .map(|metadata| metadata.len() > DEFAULT_MAX_FILE_BYTES)
                .unwrap_or(true);
            if skip {
                return WalkState::Continue;
            }

            let already = match_count.load(Ordering::Relaxed);
            if already >= limit {
                if let Ok(mut guard) = shared_state.lock() {
                    guard.truncated = true;
                }
                stop_now.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let remaining = limit.saturating_sub(already);

            let mut sink = GrepSink {
                path,
                local_matches: Vec::new(),
                remaining_limit: remaining,
                last_line: 0,
                saw_binary: false,
                hit_limit: false,
            };
            if searcher.search_path(matcher, path, &mut sink).is_err() || sink.saw_binary {
                return WalkState::Continue;
            }
            if !sink.local_matches.is_empty() || sink.hit_limit {
                if let Ok(mut guard) = shared_state.lock() {
                    let space = limit.saturating_sub(guard.matches.len());
                    if sink.local_matches.len() > space {
                        guard
                            .matches
                            .extend(sink.local_matches.into_iter().take(space));
                        guard.truncated = true;
                    } else {
                        guard.matches.extend(sink.local_matches);
                        if sink.hit_limit {
                            guard.truncated = true;
                        }
                    }
                    let new_len = guard.matches.len();
                    match_count.store(new_len, Ordering::Relaxed);
                    if guard.truncated {
                        stop_now.store(true, Ordering::Relaxed);
                        return WalkState::Quit;
                    }
                }
            }
            WalkState::Continue
        })
    });

    let mut state = shared_state
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let partial = partial_flag.load(Ordering::Relaxed);

    // Display compact paths relative to the workspace when the search root
    // lives inside it (matching the Python reference), otherwise relative to
    // the search root.
    let workspace = policy.resolve_path(".");
    let display_root = if base.starts_with(&workspace) {
        workspace
    } else {
        base
    };

    state
        .matches
        .sort_by(|left, right| left.path.cmp(&right.path).then(left.line.cmp(&right.line)));

    let mut matches: Vec<Value> = Vec::with_capacity(state.matches.len());
    for item in &state.matches {
        if format == "json" {
            matches.push(json!({
                "path": item.path.to_string_lossy(),
                "line": item.line,
                "text": item.text,
            }));
        } else {
            let display = relative_slash_path(&display_root, &item.path);
            let line = item.line;
            let text = &item.text;
            matches.push(Value::String(format!("{display}:{line}: {text}")));
        }
    }

    let count = matches.len();
    Ok(json!({
        "matches": matches,
        "count": count,
        "truncated": state.truncated,
        "partial": partial,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = format!(
                "rhm-fs-search-{label}-{}-{}",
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

    fn write_test_file(root: &Path, relative: &str, contents: &[u8]) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent directory");
        }
        fs::write(&path, contents).expect("write test file");
        path
    }

    fn file_names(result: &Value) -> Vec<String> {
        result["files"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|file| file_name_string(Path::new(file)))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn match_lines(result: &Value) -> Vec<u64> {
        result["matches"]
            .as_array()
            .map(|matches| {
                matches
                    .iter()
                    .map(|item| item["line"].as_u64().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn match_texts(result: &Value) -> Vec<&str> {
        result["matches"]
            .as_array()
            .map(|matches| {
                matches
                    .iter()
                    .map(|item| item["text"].as_str().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn tool_definitions_expose_expected_schemas() {
        let definitions = search_tool_definitions();
        let names: Vec<&str> = definitions.iter().map(|tool| tool.name).collect();
        assert_eq!(names, vec!["glob_find", "grep_search"]);

        let glob = definitions
            .iter()
            .find(|tool| tool.name == "glob_find")
            .expect("glob_find definition");
        assert_eq!(glob.input_schema["required"], json!(["pattern"]));
        let properties = &glob.input_schema["properties"];
        for key in [
            "pattern",
            "path",
            "max_depth",
            "max_results",
            "include_ignored",
            "time_budget_ms",
            "use_index",
        ] {
            assert!(
                properties.get(key).is_some(),
                "missing glob_find property {key}"
            );
        }
        assert_eq!(
            properties["use_index"]["enum"],
            json!(["auto", "only", "off"])
        );

        let grep = definitions
            .iter()
            .find(|tool| tool.name == "grep_search")
            .expect("grep_search definition");
        assert_eq!(grep.input_schema["required"], json!(["pattern"]));
        let properties = &grep.input_schema["properties"];
        for key in [
            "pattern",
            "path",
            "glob",
            "ignore_case",
            "fixed",
            "context",
            "limit",
            "max_depth",
            "include_ignored",
            "format",
            "time_budget_ms",
        ] {
            assert!(
                properties.get(key).is_some(),
                "missing grep_search property {key}"
            );
        }
        assert_eq!(properties["format"]["enum"], json!(["compact", "json"]));
        assert_eq!(properties["format"]["default"], "compact");
    }

    #[test]
    fn glob_find_matches_basename_and_path_patterns() {
        let dir = TestDir::new("glob-match");
        write_test_file(dir.path(), "alpha.rs", b"");
        write_test_file(dir.path(), "beta.txt", b"");
        write_test_file(dir.path(), "nested/gamma.rs", b"");
        let policy = dir.policy();

        let result = glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "off" })).unwrap();
        assert_eq!(file_names(&result), vec!["alpha.rs", "gamma.rs"]);
        assert_eq!(result["count"], 2);
        assert_eq!(result["truncated"], false);
        assert_eq!(result["partial"], false);
        assert_eq!(result["backend"], "ignore");
        assert!(result["elapsed_ms"].is_u64());

        let result = glob_find(
            &policy,
            &json!({ "pattern": "nested/*.rs", "use_index": "off" }),
        )
        .unwrap();
        assert_eq!(file_names(&result), vec!["gamma.rs"]);

        let result = glob_find(
            &policy,
            &json!({ "pattern": "**/*.rs", "use_index": "off" }),
        )
        .unwrap();
        assert_eq!(file_names(&result), vec!["alpha.rs", "gamma.rs"]);
    }

    #[test]
    fn glob_find_prunes_skip_dirs_unless_include_ignored() {
        let dir = TestDir::new("glob-prune");
        write_test_file(dir.path(), "root_hit.rs", b"");
        write_test_file(dir.path(), "node_modules/node_hit.rs", b"");
        write_test_file(dir.path(), ".git/git_hit.rs", b"");
        write_test_file(dir.path(), "target/target_hit.rs", b"");
        write_test_file(dir.path(), "__pycache__/cache_hit.rs", b"");
        let policy = dir.policy();

        let result = glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "off" })).unwrap();
        assert_eq!(file_names(&result), vec!["root_hit.rs"]);

        let result = glob_find(
            &policy,
            &json!({ "pattern": "*.rs", "include_ignored": true }),
        )
        .unwrap();
        let mut names = file_names(&result);
        names.sort();
        assert_eq!(
            names,
            vec![
                "cache_hit.rs",
                "git_hit.rs",
                "node_hit.rs",
                "root_hit.rs",
                "target_hit.rs",
            ]
        );
    }

    #[test]
    fn glob_find_prunes_new_noise_dirs_and_webview2_unless_include_ignored() {
        let dir = TestDir::new("glob-noise-prune");
        write_test_file(dir.path(), "root_hit.rs", b"");
        for skipped in ["dist", "build", ".next", "out", "coverage"] {
            write_test_file(dir.path(), &format!("{skipped}/noise_hit.rs"), b"");
        }
        write_test_file(dir.path(), "App.exe.WebView2/cache_hit.rs", b"");
        let policy = dir.policy();

        // Direct helper assertions cover the Windows case-insensitive path
        // without needing to create those spellings on Linux.
        for name in [
            "dist",
            "build",
            ".next",
            "out",
            "coverage",
            "App.exe.WebView2",
            "app.EXE.webview2",
        ] {
            assert!(should_skip_dir(name), "expected {name} to be skipped");
        }
        for name in ["src", "builds", "outbox", "coverage-report"] {
            assert!(!should_skip_dir(name), "expected {name} to stay searchable");
        }

        let result = glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "off" })).unwrap();
        assert_eq!(file_names(&result), vec!["root_hit.rs"]);

        let result = glob_find(
            &policy,
            &json!({
                "pattern": "*.rs",
                "use_index": "off",
                "include_ignored": true
            }),
        )
        .unwrap();
        let mut names = file_names(&result);
        names.sort();
        assert_eq!(
            names,
            vec![
                "cache_hit.rs",
                "noise_hit.rs",
                "noise_hit.rs",
                "noise_hit.rs",
                "noise_hit.rs",
                "noise_hit.rs",
                "root_hit.rs",
            ]
        );
    }

    #[test]
    fn glob_find_skips_sensitive_credentials_and_rhm_directories() {
        let dir = TestDir::new("glob-sensitive");
        write_test_file(dir.path(), "visible.txt", b"");
        write_test_file(dir.path(), "nested/also_visible.txt", b"");
        write_test_file(dir.path(), ".mcp_token", b"secret");
        write_test_file(dir.path(), ".mcp_password_hash", b"secret");
        write_test_file(dir.path(), "orchestrator.json", b"{}");
        write_test_file(
            dir.path(),
            "remote-harness-mcp/gdrive_token.json",
            b"{\"token\":1}",
        );
        let policy = dir.policy();

        // Sensitive entries are pruned even when ignored directories are
        // requested, and skipping them must never fail the whole search.
        for include_ignored in [false, true] {
            let result = glob_find(
                &policy,
                &json!({
                    "pattern": "**/*",
                    "use_index": "off",
                    "include_ignored": include_ignored
                }),
            )
            .expect("sensitive entries must not fail glob_find");
            let mut names = file_names(&result);
            names.sort();
            assert_eq!(names, vec!["also_visible.txt", "visible.txt"]);
        }
    }

    #[test]
    fn glob_find_honors_max_results_and_max_depth() {
        let dir = TestDir::new("glob-limits");
        for index in 0..5 {
            write_test_file(dir.path(), &format!("file{index}.txt"), b"");
        }
        write_test_file(dir.path(), "one/mid.txt", b"");
        write_test_file(dir.path(), "one/two/deep.txt", b"");
        let policy = dir.policy();

        let result = glob_find(
            &policy,
            &json!({ "pattern": "*.txt", "max_results": 2, "use_index": "off" }),
        )
        .unwrap();
        assert_eq!(result["count"], 2);
        assert_eq!(result["files"].as_array().unwrap().len(), 2);
        assert_eq!(result["truncated"], true);

        let result = glob_find(
            &policy,
            &json!({ "pattern": "*.txt", "max_depth": 1, "use_index": "off" }),
        )
        .unwrap();
        let names = file_names(&result);
        assert!(names.contains(&"file0.txt".to_string()));
        assert!(names.contains(&"mid.txt".to_string()));
        assert!(!names.contains(&"deep.txt".to_string()));

        let result = glob_find(
            &policy,
            &json!({ "pattern": "*.txt", "max_depth": 0, "use_index": "off" }),
        )
        .unwrap();
        let names = file_names(&result);
        assert_eq!(names.len(), 5);
        assert!(names.iter().all(|name| name.starts_with("file")));
    }

    #[test]
    fn glob_find_parallel_walk_is_sorted_and_deterministic() {
        let dir = TestDir::new("glob-parallel");
        for index in 0..80 {
            write_test_file(
                dir.path(),
                &format!("tree/d{}/nested/file{index:03}.rs", index % 7),
                b"",
            );
        }
        let policy = dir.policy();
        let args = json!({ "pattern": "**/*.rs", "use_index": "off", "max_results": 200 });

        let first = glob_find(&policy, &args).unwrap();
        let second = glob_find(&policy, &args).unwrap();
        assert_eq!(first["files"], second["files"]);
        assert_eq!(first["count"], 80);
        assert_eq!(first["truncated"], false);

        let files: Vec<&str> = first["files"]
            .as_array()
            .expect("files array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(files.windows(2).all(|window| window[0] <= window[1]));

        // Applying a limit must keep the sorted prefix rather than whichever
        // subset the parallel workers happened to visit first.
        let limited = glob_find(
            &policy,
            &json!({ "pattern": "**/*.rs", "use_index": "off", "max_results": 5 }),
        )
        .unwrap();
        assert_eq!(limited["count"], 5);
        assert_eq!(limited["truncated"], true);
        assert_eq!(limited["files"], json!(files[..5]));
    }

    #[test]
    fn glob_find_reports_errors_for_missing_patterns_and_paths() {
        let dir = TestDir::new("glob-errors");
        let policy = dir.policy();

        let error = glob_find(&policy, &json!({})).unwrap_err();
        assert!(error.contains("pattern is required"));

        let error = glob_find(
            &policy,
            &json!({ "pattern": "*.rs", "path": "does-not-exist" }),
        )
        .unwrap_err();
        assert!(error.contains("Path not found"));

        let error = glob_find(&policy, &json!({ "pattern": "[" })).unwrap_err();
        assert!(error.contains("invalid glob pattern"));
    }

    #[test]
    fn grep_search_supports_regex_and_ignore_case() {
        let dir = TestDir::new("grep-case");
        write_test_file(dir.path(), "sample.txt", b"Alpha\nbeta\nalpha\n");
        let policy = dir.policy();

        let result =
            grep_search(&policy, &json!({ "pattern": "alpha", "format": "json" })).unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(match_lines(&result), vec![3]);
        assert_eq!(match_texts(&result), vec!["alpha"]);

        let result = grep_search(
            &policy,
            &json!({ "pattern": "alpha", "ignore_case": true, "format": "json" }),
        )
        .unwrap();
        assert_eq!(result["count"], 2);
        assert_eq!(match_lines(&result), vec![1, 3]);
    }

    #[test]
    fn grep_search_fixed_treats_the_pattern_literally() {
        let dir = TestDir::new("grep-fixed");
        write_test_file(dir.path(), "fixed.txt", b"A.p.b\nAxpxb\n");
        let policy = dir.policy();

        let result =
            grep_search(&policy, &json!({ "pattern": "A.p.b", "format": "json" })).unwrap();
        assert_eq!(result["count"], 2);

        let result = grep_search(
            &policy,
            &json!({ "pattern": "A.p.b", "fixed": true, "format": "json" }),
        )
        .unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(match_texts(&result), vec!["A.p.b"]);
    }

    #[test]
    fn grep_search_glob_filters_files_and_respects_include_ignored() {
        let dir = TestDir::new("grep-glob");
        write_test_file(dir.path(), "hit.rs", b"needle\n");
        write_test_file(dir.path(), "hit.txt", b"needle\n");
        write_test_file(dir.path(), "node_modules/hidden.txt", b"needle\n");
        let policy = dir.policy();

        let result = grep_search(
            &policy,
            &json!({ "pattern": "needle", "glob": "*.rs", "format": "json" }),
        )
        .unwrap();
        assert_eq!(result["count"], 1);
        assert!(result["matches"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("hit.rs"));

        let result = grep_search(
            &policy,
            &json!({ "pattern": "needle", "glob": "*.txt", "format": "json" }),
        )
        .unwrap();
        assert_eq!(result["count"], 1);

        let result = grep_search(
            &policy,
            &json!({
                "pattern": "needle",
                "glob": "*.txt",
                "include_ignored": true,
                "format": "json"
            }),
        )
        .unwrap();
        assert_eq!(result["count"], 2);
    }

    #[test]
    fn grep_search_skips_sensitive_credentials_and_rhm_directories() {
        let dir = TestDir::new("grep-sensitive");
        write_test_file(dir.path(), "visible.txt", b"needle\n");
        write_test_file(dir.path(), "nested/also_visible.txt", b"needle\n");
        write_test_file(dir.path(), ".mcp_token", b"needle\n");
        write_test_file(dir.path(), ".mcp_password_hash", b"needle\n");
        write_test_file(dir.path(), "orchestrator.json", b"needle\n");
        write_test_file(
            dir.path(),
            "remote-harness-mcp/gdrive_token.json",
            b"needle\n",
        );
        let policy = dir.policy();

        for include_ignored in [false, true] {
            let result = grep_search(
                &policy,
                &json!({
                    "pattern": "needle",
                    "format": "json",
                    "include_ignored": include_ignored
                }),
            )
            .expect("sensitive entries must not fail grep_search");
            assert_eq!(result["count"], 2);
            let paths: Vec<&str> = result["matches"]
                .as_array()
                .expect("matches array")
                .iter()
                .filter_map(|item| item["path"].as_str())
                .collect();
            assert!(
                paths
                    .iter()
                    .all(|path| path.ends_with("visible.txt") || path.ends_with("also_visible.txt")),
                "sensitive files leaked into grep results: {paths:?}"
            );
        }
    }

    #[test]
    fn grep_search_reports_context_and_compact_lines() {
        let dir = TestDir::new("grep-context");
        write_test_file(dir.path(), "sample.txt", b"zero\nneedle\none\ntwo\n");
        let policy = dir.policy();

        let json_result = grep_search(
            &policy,
            &json!({ "pattern": "needle", "context": 1, "format": "json" }),
        )
        .unwrap();
        assert_eq!(json_result["count"], 3);
        assert_eq!(match_lines(&json_result), vec![1, 2, 3]);
        assert_eq!(match_texts(&json_result), vec!["zero", "needle", "one"]);
        assert_eq!(json_result["truncated"], false);
        assert_eq!(json_result["partial"], false);

        let compact = grep_search(&policy, &json!({ "pattern": "needle", "context": 1 })).unwrap();
        assert_eq!(compact["count"], 3);
        let matches = compact["matches"].as_array().unwrap();
        assert!(matches.iter().all(Value::is_string));
        assert!(matches
            .iter()
            .any(|item| item.as_str() == Some("sample.txt:2: needle")));
    }

    #[test]
    fn grep_search_honors_limit_and_skips_binary_and_large_files() {
        let dir = TestDir::new("grep-limit");
        write_test_file(dir.path(), "many.txt", b"needle\nneedle\nneedle\n");
        write_test_file(dir.path(), "binary.bin", b"needle\x00needle");
        let mut large = vec![b'a'; DEFAULT_MAX_FILE_BYTES as usize + 1];
        large.extend_from_slice(b"\nneedle\n");
        write_test_file(dir.path(), "large.txt", &large);
        let policy = dir.policy();

        let result = grep_search(
            &policy,
            &json!({ "pattern": "needle", "limit": 2, "format": "json" }),
        )
        .unwrap();
        assert_eq!(result["count"], 2);
        assert_eq!(result["truncated"], true);

        let result =
            grep_search(&policy, &json!({ "pattern": "needle", "format": "json" })).unwrap();
        assert_eq!(result["count"], 3);
        assert!(result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["path"].as_str().unwrap().ends_with("many.txt")));
    }

    #[test]
    fn grep_search_reports_invalid_inputs() {
        let dir = TestDir::new("grep-errors");
        let policy = dir.policy();

        let error = grep_search(&policy, &json!({})).unwrap_err();
        assert!(error.contains("pattern is required"));

        let error = grep_search(
            &policy,
            &json!({ "pattern": "needle", "path": "missing-dir" }),
        )
        .unwrap_err();
        assert!(error.contains("Path not found"));

        let error = grep_search(&policy, &json!({ "pattern": "(" })).unwrap_err();
        assert!(error.contains("invalid regular expression"));

        let error = grep_search(&policy, &json!({ "pattern": "x", "glob": 7 })).unwrap_err();
        assert!(error.contains("glob must be a string"));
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

    #[test]
    fn glob_find_use_index_only_returns_fresh_index_hits_without_live_scan() {
        let dir = TestDir::new("glob-index-only");
        write_test_file(dir.path(), "alpha.rs", b"alpha");
        write_test_file(dir.path(), "beta.txt", b"beta");
        let db = dir.path().join("fresh-index.db");
        let root = dir.path().to_path_buf();
        let policy = dir.policy();

        let index = crate::fs_index::FsIndex::open(&db).expect("open index");
        index
            .refresh_roots(std::slice::from_ref(&root), 5_000)
            .expect("refresh index");

        let result = with_index_db(&db, || {
            glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "only" }))
                .expect("index-only glob")
        });
        assert_eq!(result["indexed"], true);
        assert_eq!(result["stale"], false);
        assert_eq!(result["backend"], "sqlite_fts5");
        assert_eq!(result["count"], 1);
        assert_eq!(file_names(&result), vec!["alpha.rs"]);

        // Deleting the file proves the result came from the index instead of a
        // live fallback scan.
        fs::remove_file(dir.path().join("alpha.rs")).expect("remove indexed file");
        let result = with_index_db(&db, || {
            glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "only" }))
                .expect("index-only glob after delete")
        });
        assert_eq!(result["count"], 1);
        assert_eq!(file_names(&result), vec!["alpha.rs"]);
    }

    #[test]
    fn glob_find_use_index_only_reports_a_stale_index_marker() {
        let dir = TestDir::new("glob-index-stale");
        write_test_file(dir.path(), "alpha.rs", b"alpha");
        let db = dir.path().join("stale-index.db");
        let root = dir.path().to_path_buf();
        let policy = dir.policy();

        let index = crate::fs_index::FsIndex::open(&db).expect("open index");
        index
            .refresh_roots(std::slice::from_ref(&root), 5_000)
            .expect("refresh index");

        // Age the root past the index TTL without touching the files on disk.
        let connection = rusqlite::Connection::open(&db).expect("open index db");
        let aged = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_secs() as i64
            - crate::fs_index::DEFAULT_MAX_AGE_SEC
            - 60;
        connection
            .execute("UPDATE roots SET indexed_at = ?1", rusqlite::params![aged])
            .expect("age root");
        drop(connection);

        let result = with_index_db(&db, || {
            glob_find(&policy, &json!({ "pattern": "*.rs", "use_index": "only" }))
                .expect("index-only stale glob")
        });
        assert_eq!(result["indexed"], true);
        assert_eq!(result["stale"], true);
        assert_eq!(result["files"], json!([]));
        assert_eq!(result["count"], 0);
        assert_eq!(result["backend"], "sqlite_fts5");
        assert!(
            result["age_sec"].as_i64().unwrap_or_default() >= crate::fs_index::DEFAULT_MAX_AGE_SEC
        );

        // `auto` must not return the stale marker (it falls back live).
        let fresh_scan = with_index_db(&db, || {
            glob_find(&policy, &json!({ "pattern": "*.rs" })).expect("auto glob")
        });
        assert_eq!(fresh_scan["backend"], "ignore");
        assert_eq!(fresh_scan["count"], 1);
    }

    fn create_dir_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_ok() {
                return true;
            }
            std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|output| output.status.success())
        }
    }

    struct ScopedHomeEnv {
        previous_home: Option<std::ffi::OsString>,
        previous_profile: Option<std::ffi::OsString>,
    }

    impl ScopedHomeEnv {
        fn install(home: &Path) -> Self {
            let guard = Self {
                previous_home: std::env::var_os("HOME"),
                previous_profile: std::env::var_os("USERPROFILE"),
            };
            std::env::set_var("HOME", home.as_os_str());
            std::env::set_var("USERPROFILE", home.as_os_str());
            guard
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

    #[test]
    fn glob_find_and_grep_search_block_sensitive_dirs_under_symlinked_walk_root() {
        let _lock = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TestDir::new("symlinked-home-root");
        let real_home = dir.path().join("real-home");
        write_test_file(&real_home, ".ssh/id_rsa", b"PRIVATE_KEY_SECRET\n");
        write_test_file(&real_home, "visible.txt", b"hello visible\n");

        let work_dir = dir.path().join("work");
        fs::create_dir_all(&work_dir).expect("create work directory");
        let home_link = work_dir.join("home_link");
        assert!(
            create_dir_link(&real_home, &home_link),
            "create symlink/junction from work/home_link to fake home"
        );

        let _env = ScopedHomeEnv::install(&real_home);
        let policy = dir.policy();
        let link_str = home_link.to_string_lossy().into_owned();

        for include_ignored in [false, true] {
            let glob_result = glob_find(
                &policy,
                &json!({
                    "path": &link_str,
                    "pattern": "**/*",
                    "use_index": "off",
                    "include_ignored": include_ignored
                }),
            )
            .expect("glob_find under symlinked home root");
            assert_eq!(file_names(&glob_result), vec!["visible.txt"]);
            let files = glob_result["files"].as_array().expect("files array");
            assert!(
                files[0]
                    .as_str()
                    .is_some_and(|path| path.starts_with(&link_str)),
                "caller-visible prefix should be preserved: {files:?}"
            );

            let grep_result = grep_search(
                &policy,
                &json!({
                    "path": &link_str,
                    "pattern": "PRIVATE_KEY_SECRET|hello visible",
                    "include_ignored": include_ignored,
                    "format": "json"
                }),
            )
            .expect("grep_search under symlinked home root");
            assert_eq!(grep_result["count"], 1);
            let matches = grep_result["matches"].as_array().expect("matches array");
            assert!(matches[0]["path"]
                .as_str()
                .is_some_and(|path| path.ends_with("visible.txt") && path.starts_with(&link_str)));
        }
    }
}
