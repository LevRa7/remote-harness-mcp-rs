use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

#[derive(Debug, Clone)]
pub struct NodePolicy {
    pub workspace: PathBuf,
    pub read_only: bool,
    /// When non-empty, mutating tools may only touch paths under one of these
    /// roots. Relative roots are resolved against [`NodePolicy::workspace`].
    pub write_roots: Vec<PathBuf>,
    /// Additional roots permitted under the workspace sandbox (for example,
    /// an isolated sibling `.rhm-worktrees/<repo>-<run>` directory).
    pub extra_sandbox_roots: Vec<PathBuf>,
    pub allow_shell: bool,
    pub allow_desktop_input: bool,
    pub server_name: String,
}

pub fn default_server_name() -> String {
    sysinfo::System::host_name()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "remote-harness-mcp-rs".to_string())
}

/// Default per-user configuration directory for RemoteHarnessMCP.
///
/// Resolves `%APPDATA%\RemoteHarnessMCP` on Windows and
/// `$XDG_CONFIG_HOME/RemoteHarnessMCP` (or `~/.config/RemoteHarnessMCP`) on Unix.
pub fn default_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("RemoteHarnessMCP");
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join("AppData")
                    .join("Roaming")
                    .join("RemoteHarnessMCP");
            }
        }
        std::env::temp_dir().join("RemoteHarnessMCP")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("RemoteHarnessMCP");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join(".config")
                    .join("RemoteHarnessMCP");
            }
        }
        PathBuf::from(".config").join("RemoteHarnessMCP")
    }
}

impl Default for NodePolicy {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            read_only: false,
            write_roots: Vec::new(),
            extra_sandbox_roots: Vec::new(),
            allow_shell: true,
            allow_desktop_input: cfg!(any(windows, target_os = "linux", target_os = "macos")),
            server_name: default_server_name(),
        }
    }
}

impl NodePolicy {
    /// Resolve a user-supplied path against the workspace and normalize `.` /
    /// `..` lexically. The returned path is what tool results report and what
    /// the write guards inspect.
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace.join(candidate)
        };
        normalize_lexically(&joined)
    }

    /// Reject a target that is outside the active workspace sandbox.
    ///
    /// The comparison canonicalizes both sides (resolving symlinked parents)
    /// and then checks component-wise containment, so `..` traversal and
    /// symlinks that point out of the sandbox are rejected. When no sandbox is
    /// enabled this is a no-op.
    pub fn with_extra_sandbox_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.extra_sandbox_roots.push(root.into());
        self
    }

    pub fn check_sandbox_path(&self, target: &Path) -> Result<(), String> {
        let Some(workspace) = crate::node_tools::active_sandbox_root() else {
            return Ok(());
        };
        let workspace = canonicalize_lossy(&workspace);
        let target = canonicalize_lossy(target);
        if path_contains(&workspace, &target) {
            return Ok(());
        }
        for extra in &self.extra_sandbox_roots {
            let extra_root = canonicalize_lossy(extra);
            if path_contains(&extra_root, &target) {
                return Ok(());
            }
        }
        Err(format!(
            "sandbox: path is outside the sandboxed workspace {}: {}",
            workspace.display(),
            target.display()
        ))
    }

    /// Reject a target that would read or exfiltrate sensitive node or user
    /// credentials and configuration (SEC-05).
    ///
    /// Covered targets:
    /// * RemoteHarnessMCP configuration/state directories
    ///   (`%APPDATA%\RemoteHarnessMCP`, `~/.config/remote-harness-mcp`,
    ///   `~/.remote-harness-mcp`, `~/.rhm-node`, ...) and Tailscale state
    ///   directories (`.tsnet-state`),
    /// * node credential/config files (`.mcp_token`, `.mcp_password_hash`,
    ///   `orchestrator.json`, `gdrive_token.json`, `gdrive_client.json`),
    /// * user credential directories under the home/profile dir (`~/.ssh`,
    ///   `~/.aws`, `~/.dsh`, `~/.gnupg`, `~/.kube`).
    ///
    /// Both the lexical and the canonicalized form of `target` are checked, so
    /// `..` traversal and symlinks that point at a protected location are
    /// rejected too; comparison is component-wise and case-insensitive on
    /// Windows. Ordinary workspace and temp directories stay readable.
    /// Mutating tools enforce the same rule through [`NodePolicy::check_write`].
    pub fn check_read(&self, target: &Path) -> Result<(), String> {
        check_read_path(target)
    }

    /// [`NodePolicy::resolve_path`] followed by [`NodePolicy::check_read`] and
    /// [`NodePolicy::check_sandbox_path`].
    ///
    /// Every tool that accepts a caller-supplied path should use this instead of
    /// resolving the path directly, so the active sandbox cannot be bypassed and
    /// sensitive credential/config targets are refused (SEC-05). Sensitive
    /// targets are checked before the sandbox so their refusal is categorical:
    /// it never depends on transient sandbox state.
    pub fn resolve_path_checked(&self, raw: &str) -> Result<PathBuf, String> {
        let target = self.resolve_path(raw);
        self.check_read(&target)?;
        self.check_sandbox_path(&target)?;
        Ok(target)
    }

    /// Shared guard for every mutating filesystem operation.
    pub fn check_write(&self, target: &Path, raw_path: Option<&str>) -> Result<(), String> {
        if self.read_only {
            return Err("server is in read-only mode".to_string());
        }

        // SEC-05 applies to writes as well: credentials and node state must
        // never be mutated through a tool, even if a caller reaches
        // `check_write` without a preceding `resolve_path_checked`.
        if let Some(reason) = sensitive_read_reason(target) {
            return Err(format!(
                "sensitive path: {reason} is protected from tool access: {}",
                target.display()
            ));
        }

        let protected =
            is_protected_git_path(target) || raw_path.is_some_and(is_protected_git_path);
        if protected {
            return Err(format!(
                "protected git path: writing to .git control files is forbidden \
                 (.git, .git/config, .git/hooks, .git/commondir, .git/gitdir, \
                 .git/modules/**/{{config,hooks,commondir,gitdir}}, \
                 .git/worktrees/**/{{config,hooks,commondir,gitdir}}): {}",
                target.display()
            ));
        }

        self.check_sandbox_path(target)?;

        if !self.write_roots.is_empty() && !self.within_write_roots(target) {
            return Err(format!(
                "path is outside allowed write roots: {}",
                target.display()
            ));
        }

        Ok(())
    }

    fn within_write_roots(&self, target: &Path) -> bool {
        let target = canonicalize_lossy(target);
        for root in &self.write_roots {
            let resolved_root = if root.is_absolute() {
                root.clone()
            } else {
                self.workspace.join(root)
            };
            let resolved_root = normalize_lexically(&resolved_root);
            let root = canonicalize_lossy(&resolved_root);
            if path_contains(&root, &target) {
                return true;
            }
        }
        false
    }
}

/// Return true if `path` targets git control metadata (SEC-12):
///
/// * the `.git` entry itself — a regular gitdir pointer file used by
///   worktrees and submodules, or the root of the repository metadata,
/// * `.git/hooks/*`, `.git/config`, `.git/config.worktree`, `.git/commondir`,
///   and `.git/gitdir`,
/// * `.git/modules/**` metadata: `hooks`, `config`, `config.worktree`,
///   `commondir`, and `gitdir`, including entries nested deeper under `modules`
///   (submodule hooks/config/gitdir links),
/// * `.git/worktrees/**` metadata: `config`, `config.worktree`, `hooks`,
///   `commondir`, and `gitdir` (per-worktree configuration, hooks, and the
///   links that let one worktree redirect another's metadata).
///
/// The comparison is case-insensitive everywhere and additionally strips NTFS
/// alternate data streams plus trailing dots/spaces on Windows, matching the
/// Python reference guard.
pub fn is_protected_git_path(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return false;
    }

    let lexical = normalize_lexically(path);
    let canonical = canonicalize_lossy(path);
    let mut variants = vec![lexical];
    if !variants.contains(&canonical) {
        variants.push(canonical);
    }

    variants
        .iter()
        .any(|candidate| has_protected_git_segments(candidate))
}

/// Lexically normalize a path: collapse `.` components and apply `..` without
/// touching the filesystem (and without escaping a root).
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let (pop_last, push_parent) = {
                    let last = result.components().next_back();
                    (
                        matches!(last, Some(Component::Normal(_))),
                        matches!(last, None | Some(Component::ParentDir)),
                    )
                };
                if pop_last {
                    result.pop();
                } else if push_parent && !result.has_root() {
                    // Consecutive `..` components must survive normalization:
                    // popping one with another `..` would silently rewrite
                    // `../../secret.txt` into `../secret.txt`.
                    result.push("..");
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                result.push(component.as_os_str());
            }
        }
    }
    result
}

fn is_protected_git_metadata_name(part: &str) -> bool {
    matches!(
        part,
        "hooks" | "config" | "config.worktree" | "commondir" | "gitdir"
    )
}

fn has_protected_git_segments(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(normalize_git_part(&part.to_string_lossy())),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect();

    parts.iter().enumerate().any(|(index, part)| {
        if part != ".git" {
            return false;
        }
        // `.git/hooks/*`, `.git/config`, `.git/config.worktree`,
        // `.git/commondir`, and `.git/gitdir`.
        if parts
            .get(index + 1)
            .is_some_and(|next| is_protected_git_metadata_name(next))
        {
            return true;
        }
        // The `.git` entry itself: the gitdir pointer file a worktree or
        // submodule writes next to its checkout (SEC-12), or the root of the
        // repository metadata.
        if index + 1 == parts.len() {
            return true;
        }
        // `.git/modules/**`: submodule metadata, nested included (SEC-12).
        if parts.get(index + 1).is_some_and(|next| next == "modules")
            && parts
                .get(index + 2..)
                .is_some_and(|rest| rest.iter().any(|part| is_protected_git_metadata_name(part)))
        {
            return true;
        }
        // `.git/worktrees/**`: per-worktree configuration, hooks, and the
        // `commondir`/`gitdir` links into the shared metadata (SEC-12).
        if parts.get(index + 1).is_some_and(|next| next == "worktrees")
            && parts
                .get(index + 2..)
                .is_some_and(|rest| rest.iter().any(|part| is_protected_git_metadata_name(part)))
        {
            return true;
        }
        false
    })
}

fn normalize_git_part(part: &str) -> String {
    let mut cleaned = part.to_ascii_lowercase();

    if cfg!(windows) {
        // Win32 silently ignores NTFS alternate data streams and trailing dots
        // or spaces, so `.git/config::$DATA` and `.git/config.` both reach the
        // real config file. Match that resolution before comparing segments.
        if let Some(colon) = cleaned.find(':') {
            let drive_letter = cleaned.len() == 2 && cleaned.as_bytes().get(1) == Some(&b':');
            if !drive_letter {
                cleaned.truncate(colon);
            }
        }
        cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    }

    cleaned
}

// ---------------------------------------------------------------------------
// Sensitive read targets (SEC-05)
// ---------------------------------------------------------------------------

/// RemoteHarnessMCP configuration/state directory names, matched against any
/// path component so the directory itself and everything inside it is
/// protected wherever it lives (`%APPDATA%\RemoteHarnessMCP`,
/// `~/.config/remote-harness-mcp`, `~/.remote-harness-mcp`, `~/.rhm-node`, a
/// portable `.tsnet-state` directory, ...).
const SENSITIVE_RHM_DIR_NAMES: &[&str] = &[
    "remoteharnessmcp",
    "remote-harness-mcp",
    ".remote-harness-mcp",
    ".rhm-node",
    ".tsnet-state",
];

/// Sensitive node credential/config file names, matched against the final path
/// component only.
const SENSITIVE_NODE_FILE_NAMES: &[&str] = &[
    ".mcp_token",
    ".mcp_password_hash",
    "orchestrator.json",
    "gdrive_token.json",
    "gdrive_client.json",
];

/// Sensitive user credential directories, resolved against the home/profile
/// dir.
const SENSITIVE_HOME_DIR_NAMES: &[&str] = &[".ssh", ".aws", ".dsh", ".gnupg", ".kube"];

/// Dynamically registered sensitive files or directories (e.g. custom
/// `--token-file` or `--state-dir` passed on the CLI).
static EXTRA_SENSITIVE_PATHS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

fn extra_sensitive_paths() -> &'static RwLock<Vec<PathBuf>> {
    EXTRA_SENSITIVE_PATHS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Register a custom sensitive file or directory path (such as `--token-file`
/// or `--state-dir`) so SEC-05 read/share/index guards protect it alongside
/// the built-in paths.
pub fn register_sensitive_path(path: impl Into<PathBuf>) {
    let raw = path.into();
    if raw.as_os_str().is_empty() {
        return;
    }
    let lexical = normalize_lexically(&raw);
    let canonical = canonicalize_lossy(&raw);
    let mut guard = extra_sensitive_paths()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for candidate in [lexical, canonical] {
        if !candidate.as_os_str().is_empty() && !guard.iter().any(|p| p == &candidate) {
            guard.push(candidate);
        }
    }
}

/// SEC-05 guard behind [`NodePolicy::check_read`]: reject paths that point at
/// node credentials/configuration, node state, or user credential directories.
///
/// This is the standalone form used by code that walks paths without a policy
/// handle (archive packing, share serving); [`NodePolicy::check_read`] applies
/// exactly the same rule.
pub fn check_read_path(target: &Path) -> Result<(), String> {
    match sensitive_read_reason(target) {
        Some(reason) => Err(format!(
            "sensitive path: {reason} is protected from tool access: {}",
            target.display()
        )),
        None => Ok(()),
    }
}

/// True when `target` points at sensitive node or user credentials/config
/// (SEC-05). Cheap boolean form of [`check_read_path`].
pub fn is_sensitive_read_path(target: &Path) -> bool {
    sensitive_read_reason(target).is_some()
}

/// Fast, symlink-aware sensitive-path check for a single directory-walk entry.
///
/// Parallel walkers (`follow_links(false)`) already vetted their explicit root
/// with [`is_sensitive_read_path`], and the walker never descends through a
/// symlinked directory. For ordinary entries the lexical/component check is
/// therefore sufficient and avoids the per-entry canonicalization syscalls that
/// dominated large walks. The one case that still needs a filesystem lookup is
/// the entry itself being a symlink: its target may be a protected credential
/// directory even though its visible name is innocuous.
pub fn is_sensitive_read_path_fast(target: &Path, is_symlink: bool) -> bool {
    if target.as_os_str().is_empty() {
        return false;
    }

    let lexical = normalize_lexically(target);
    if sensitive_read_reason_for_variant(&lexical).is_some() {
        return true;
    }
    if !is_symlink {
        return false;
    }

    let canonical = canonicalize_lossy(target);
    canonical != lexical && sensitive_read_reason_for_variant(&canonical).is_some()
}

/// Classify `target` as a sensitive read target, returning a short reason on
/// match. Both the lexical and the canonicalized form are inspected, so
/// `..` traversal and symlinks that resolve into a protected location are
/// caught as well.
///
/// This is the explicit root/target form: it canonicalizes once (the home
/// profile directories themselves are cached) and is not used per walk entry;
/// use [`is_sensitive_read_path_fast`] for that.
fn sensitive_read_reason(target: &Path) -> Option<&'static str> {
    if target.as_os_str().is_empty() {
        return None;
    }

    let lexical = normalize_lexically(target);
    if let Some(reason) = sensitive_read_reason_for_variant(&lexical) {
        return Some(reason);
    }

    let canonical = canonicalize_lossy(target);
    if canonical != lexical {
        return sensitive_read_reason_for_variant(&canonical);
    }
    None
}

fn sensitive_read_reason_for_variant(path: &Path) -> Option<&'static str> {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(sensitive_name_key(&part.to_string_lossy())),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect();

    if parts
        .iter()
        .any(|part| SENSITIVE_RHM_DIR_NAMES.contains(&part.as_str()))
    {
        return Some("the RemoteHarnessMCP configuration/state directory");
    }

    if let Some(last) = parts.last() {
        let last_lower = last.to_ascii_lowercase();
        if SENSITIVE_NODE_FILE_NAMES.contains(&last.as_str())
            || (last_lower.starts_with("gdrive_token_") && last_lower.ends_with(".json"))
        {
            return Some("the node credential or orchestrator configuration file");
        }
    }

    if let Some(lock) = EXTRA_SENSITIVE_PATHS.get() {
        let extras = lock.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        if extras
            .iter()
            .any(|protected| path_contains(protected, path))
        {
            return Some("a configured node credential or state path");
        }
    }

    // Most entries do not contain a credential-directory component. Skip the
    // `dirs` check when no component matches unless a home credential
    // directory itself is symlinked to a renamed target (`renamed_canonical_dirs`
    // is empty in the common case).
    let has_sensitive_component = parts
        .iter()
        .any(|part| SENSITIVE_HOME_DIR_NAMES.contains(&part.as_str()));

    let sensitive_dirs = sensitive_home_dirs();
    let dirs_to_check = if has_sensitive_component {
        &sensitive_dirs.dirs
    } else if !sensitive_dirs.renamed_canonical_dirs.is_empty() {
        &sensitive_dirs.renamed_canonical_dirs
    } else {
        return None;
    };

    if dirs_to_check.iter().any(|dir| path_contains(dir, path)) {
        return Some("the user credential directory");
    }

    None
}

/// Lowercased component key for sensitive-name matching. Windows resolution
/// quirks (NTFS alternate data streams, trailing dots/spaces) are stripped so
/// `orchestrator.json::$DATA` and `.MCP_TOKEN.` cannot bypass the guard.
fn sensitive_name_key(part: &str) -> String {
    let mut cleaned = part.to_ascii_lowercase();

    if cfg!(windows) {
        if let Some(colon) = cleaned.find(':') {
            let drive_letter = cleaned.len() == 2 && cleaned.as_bytes().get(1) == Some(&b':');
            if !drive_letter {
                cleaned.truncate(colon);
            }
        }
        cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    }

    cleaned
}

/// The home/profile environment values that determine which credential
/// directories are protected. Keeping the raw values in the cache key means a
/// test (or a long-running node) that changes `HOME`/`USERPROFILE` immediately
/// gets freshly resolved directories instead of stale cached ones.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HomeEnvKey {
    home: Option<OsString>,
    userprofile: Option<OsString>,
    homedrive: Option<OsString>,
    homepath: Option<OsString>,
}

impl HomeEnvKey {
    fn current() -> Self {
        Self {
            home: std::env::var_os("HOME"),
            userprofile: std::env::var_os("USERPROFILE"),
            homedrive: std::env::var_os("HOMEDRIVE"),
            homepath: std::env::var_os("HOMEPATH"),
        }
    }
}

/// Resolved credential directories for one environment snapshot.
struct SensitiveHomeDirs {
    key: HomeEnvKey,
    dirs: Vec<PathBuf>,
    /// Canonical targets of home credential directories whose final component
    /// is not in [`SENSITIVE_HOME_DIR_NAMES`] (for example `~/.ssh` symlinked
    /// to `/opt/my-keys`).
    renamed_canonical_dirs: Vec<PathBuf>,
}

static SENSITIVE_HOME_DIRS_CACHE: OnceLock<Mutex<Option<Arc<SensitiveHomeDirs>>>> = OnceLock::new();

/// Return the cached, fully resolved `~/.ssh`-style credential directories for
/// the current home/profile environment.
///
/// Before this cache existed every sensitive-path check canonicalized all 15
/// home × credential-directory combinations (plus each target variant), which
/// turned each walk entry into 11-21 `canonicalize()` syscalls. Resolution now
/// happens once per environment snapshot; the check itself is pure path
/// comparison.
fn sensitive_home_dirs() -> Arc<SensitiveHomeDirs> {
    let key = HomeEnvKey::current();
    let cache = SENSITIVE_HOME_DIRS_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(cached) = guard.as_ref() {
        if cached.key == key {
            return Arc::clone(cached);
        }
    }

    let (dirs, renamed_canonical_dirs) = resolve_sensitive_home_dirs(&key);
    let entry = Arc::new(SensitiveHomeDirs {
        key,
        dirs,
        renamed_canonical_dirs,
    });
    *guard = Some(Arc::clone(&entry));
    entry
}

fn resolve_sensitive_home_dirs(key: &HomeEnvKey) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(home) = key.home.as_ref() {
        push_unique(&mut homes, PathBuf::from(home));
    }
    if let Some(profile) = key.userprofile.as_ref() {
        push_unique(&mut homes, PathBuf::from(profile));
    }
    if let (Some(drive), Some(path)) = (key.homedrive.as_ref(), key.homepath.as_ref()) {
        push_unique(&mut homes, PathBuf::from(drive).join(path));
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut renamed_canonical_dirs: Vec<PathBuf> = Vec::new();
    for home in &homes {
        for name in SENSITIVE_HOME_DIR_NAMES {
            let dir = normalize_lexically(&home.join(name));
            if dir.as_os_str().is_empty() || dirs.contains(&dir) {
                continue;
            }
            dirs.push(dir.clone());
            // Also keep the canonical form so targets that went through
            // symlinked profile paths still compare correctly. This is the
            // only canonicalization the home profile pays per environment
            // snapshot.
            let canonical = canonicalize_lossy(&dir);
            if canonical != dir {
                if !dirs.contains(&canonical) {
                    dirs.push(canonical.clone());
                }
                let is_named_sensitive = canonical
                    .file_name()
                    .map(|part| sensitive_name_key(&part.to_string_lossy()))
                    .is_some_and(|part| SENSITIVE_HOME_DIR_NAMES.contains(&part.as_str()));
                if !is_named_sensitive && !renamed_canonical_dirs.contains(&canonical) {
                    renamed_canonical_dirs.push(canonical);
                }
            }
        }
    }
    (dirs, renamed_canonical_dirs)
}

fn push_unique(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.as_os_str().is_empty() && !dirs.contains(&candidate) {
        dirs.push(candidate);
    }
}

/// Serializes tests that temporarily set home/profile environment variables
/// (shared by the `shares` test module too).
#[cfg(test)]
pub(crate) static TEST_HOME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
pub(crate) fn path_contains(root: &Path, candidate: &Path) -> bool {
    let root: Vec<String> = root.components().map(windows_component_key).collect();
    let candidate: Vec<String> = candidate.components().map(windows_component_key).collect();

    candidate.len() >= root.len() && candidate[..root.len()] == root[..]
}

#[cfg(not(windows))]
pub(crate) fn path_contains(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Key used for component-wise Windows path containment.
///
/// Canonicalization returns `\\?\` verbatim paths while configured write roots
/// often do not, and Windows filesystems are case-insensitive. Dropping the
/// verbatim prefix, mapping verbatim UNC paths back to their normal form and
/// lowercasing every component makes both sides comparable without treating
/// `C:\foo` and `C:\foobar` as the same parent.
///
/// Normal components go through [`sensitive_name_key`] so Windows resolution
/// quirks cannot hide a protected directory from containment checks: NTFS
/// alternate data streams (`$INDEX_ALLOCATION`, `$DATA`, ...) and trailing
/// dots/spaces are silently ignored by Win32, so `.ssh::$INDEX_ALLOCATION` and
/// `.ssh.` must compare equal to `.ssh`.
#[cfg(windows)]
fn windows_component_key(component: Component<'_>) -> String {
    match component {
        Component::Prefix(prefix) => {
            let raw = prefix.as_os_str().to_string_lossy();
            let normalized = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                raw.into_owned()
            };
            normalized.to_lowercase()
        }
        Component::RootDir => "\\".to_string(),
        Component::CurDir => ".".to_string(),
        Component::ParentDir => "..".to_string(),
        Component::Normal(part) => sensitive_name_key(&part.to_string_lossy()),
    }
}

/// Canonicalize as much of `path` as exists, then append the missing tail. This
/// resolves symlinked parents for write targets that do not exist yet.
pub(crate) fn canonicalize_lossy(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let mut ancestor = path.to_path_buf();
    let mut missing: Vec<OsString> = Vec::new();

    while let Some(name) = ancestor.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent.to_path_buf();
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }

    normalize_lexically(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_git_paths_are_detected_case_insensitively() {
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new("/repo/.git/config")));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/config.worktree"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.GIT/Hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/sub/.git/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new("/repo/sub/../.git/config")));
    }

    #[test]
    fn unrelated_git_paths_are_not_protected() {
        assert!(!is_protected_git_path(Path::new("/repo/.git/config.bak")));
        assert!(!is_protected_git_path(Path::new("/repo/.git/hook")));
        assert!(!is_protected_git_path(Path::new("/repo/.git/objects/abc")));
        assert!(!is_protected_git_path(Path::new("/repo/.gitignore")));
        assert!(!is_protected_git_path(Path::new("/repo/git/config")));
    }

    #[test]
    fn resolve_path_normalizes_parent_components() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        assert_eq!(
            policy.resolve_path("a/../b/./file.txt"),
            PathBuf::from("workspace/b/file.txt")
        );
    }

    #[test]
    fn normalize_lexically_preserves_consecutive_parent_components() {
        assert_eq!(
            normalize_lexically(Path::new("../../secret.txt")),
            PathBuf::from("../../secret.txt")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/../../../b")),
            PathBuf::from("../../b")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/../..")),
            PathBuf::from("..")
        );
    }

    #[test]
    fn normalize_lexically_does_not_escape_a_root() {
        let normalized = normalize_lexically(Path::new("/../../secret.txt"));
        assert!(normalized.has_root());
        assert!(normalized.ends_with("secret.txt"));
        assert!(!normalized.to_string_lossy().contains(".."));
    }

    #[test]
    fn check_write_blocks_read_only_and_git_paths() {
        let read_only = NodePolicy {
            read_only: true,
            ..NodePolicy::default()
        };
        let error = read_only
            .check_write(Path::new("anything.txt"), None)
            .unwrap_err();
        assert!(error.contains("read-only"));

        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        let error = policy
            .check_write(Path::new("workspace/.git/config"), None)
            .unwrap_err();
        assert!(error.contains("protected git path"));
    }

    #[test]
    fn write_roots_are_resolved_against_the_workspace() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            write_roots: vec![PathBuf::from("allowed")],
            ..NodePolicy::default()
        };
        assert!(policy
            .check_write(Path::new("workspace/allowed/file.txt"), None)
            .is_ok());
        let error = policy
            .check_write(Path::new("workspace/outside.txt"), None)
            .unwrap_err();
        assert!(error.contains("outside allowed write roots"));
    }

    fn restore_env(key: &str, previous: Option<OsString>) {
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    // ------------------------------------------------------------------
    // SEC-05: sensitive read targets
    // ------------------------------------------------------------------

    #[test]
    fn check_read_blocks_rhm_config_state_and_credential_files() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        for path in [
            "workspace/RemoteHarnessMCP/config.json",
            "workspace/sub/remote-harness-mcp/gdrive_token.json",
            "workspace/.remote-harness-mcp/gdrive_client.json",
            "workspace/.rhm-node/update-state.json",
            "workspace/.tsnet-state",
            "workspace/logs/.tsnet-state/tailscaled.state",
            "workspace/orchestrator.json",
            "workspace/.mcp_token",
            "workspace/.mcp_password_hash",
            "workspace/gdrive_token.json",
            "workspace/nested/gdrive_client.json",
        ] {
            let error = policy.check_read(Path::new(path)).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {path} to be blocked: {error}"
            );
        }
    }

    #[test]
    fn check_read_allows_normal_workspace_and_temp_paths() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        // The workspace root itself and ordinary files stay readable.
        for path in [
            "workspace",
            "workspace/notes.txt",
            "workspace/src/main.rs",
            "workspace/.gitignore",
            // Component names that merely *look* like the protected ones.
            "workspace/remote-harness-mcp-rs/Cargo.toml",
            "workspace/docs/orchestrator.md",
        ] {
            assert!(
                policy.check_read(Path::new(path)).is_ok(),
                "expected {path} to stay readable"
            );
        }
        // Plain temp directories (used heavily by the test-suite) stay
        // readable, including the default share web dir name.
        let temp = std::env::temp_dir().join(format!("rhm-policy-read-ok-{}", std::process::id()));
        assert!(policy.check_read(&temp).is_ok());
        assert!(policy
            .check_read(&temp.join("remote-harness-mcp-web"))
            .is_ok());
    }

    #[test]
    fn check_write_blocks_sensitive_credential_and_state_targets() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        for target in [
            "workspace/.mcp_token",
            "workspace/.mcp_password_hash",
            "workspace/orchestrator.json",
            "workspace/gdrive_token.json",
            "workspace/nested/gdrive_client.json",
            "workspace/.remote-harness-mcp/client.json",
            "workspace/.rhm-node/update-state.json",
            "workspace/RemoteHarnessMCP/config.json",
            "workspace/.tsnet-state/tailscaled.state",
        ] {
            let error = policy.check_write(Path::new(target), None).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {target} to be protected from writes: {error}"
            );
        }
    }

    #[test]
    fn fast_sensitive_read_check_uses_lexical_components_without_canonicalizing() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-fast-read-{}-{unique}",
            std::process::id()
        ));
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        // Lexical component checks catch home credential directories, RHM
        // state directories, and credential file names without any syscall.
        for path in [
            home.join(".ssh/id_rsa"),
            home.join(".aws/credentials"),
            base.join(".remote-harness-mcp/config.json"),
            base.join(".rhm-node/state.json"),
            base.join("nested/gdrive_token.json"),
            base.join("orchestrator.json"),
        ] {
            assert!(
                is_sensitive_read_path_fast(&path, false),
                "expected {} to be pruned by the fast walk check",
                path.display()
            );
        }
        for path in [
            base.join("src/main.rs"),
            base.join("remote-harness-mcp-rs/Cargo.toml"),
            base.join("docs/orchestrator.md"),
        ] {
            assert!(
                !is_sensitive_read_path_fast(&path, false),
                "expected {} to stay visible",
                path.display()
            );
        }

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fast_sensitive_read_check_canonicalizes_symlink_entries() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-fast-link-{}-{unique}",
            std::process::id()
        ));
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");
        std::fs::write(home.join(".ssh/id_rsa"), b"key").expect("write key");
        let alias = base.join("innocuous");
        std::os::unix::fs::symlink(home.join(".ssh"), &alias).expect("create symlink");

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        // A non-symlink lexical check cannot know where `innocuous` points, so
        // the walker-specific fast form must canonicalize symlink entries.
        assert!(!is_sensitive_read_path_fast(&alias, false));
        assert!(is_sensitive_read_path_fast(&alias, true));
        assert!(is_sensitive_read_path(&alias));

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sensitive_home_dir_cache_is_keyed_by_the_current_environment() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-home-cache-{}-{unique}",
            std::process::id()
        ));
        let first = base.join("first-home");
        let second = base.join("second-home");
        for home in [&first, &second] {
            std::fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");
        }

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", first.as_os_str());
        std::env::set_var("USERPROFILE", first.as_os_str());
        assert!(is_sensitive_read_path(&first.join(".ssh/id_rsa")));
        assert!(!is_sensitive_read_path(&second.join(".ssh/id_rsa")));

        // Mutating the environment must invalidate the cached profile set even
        // though a previous check already populated it.
        std::env::set_var("HOME", second.as_os_str());
        std::env::set_var("USERPROFILE", second.as_os_str());
        assert!(is_sensitive_read_path(&second.join(".ssh/id_rsa")));
        assert!(!is_sensitive_read_path(&first.join(".ssh/id_rsa")));

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn check_read_blocks_user_credential_dirs_under_home() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base =
            std::env::temp_dir().join(format!("rhm-policy-home-{}-{unique}", std::process::id()));
        let home = base.join("home");
        for dir in [".ssh", ".aws", ".dsh", ".gnupg", ".kube"] {
            std::fs::create_dir_all(home.join(dir)).expect("create credential dir");
        }
        std::fs::write(home.join(".ssh/id_rsa"), b"key").expect("write key");
        std::fs::write(home.join(".aws/credentials"), b"creds").expect("write aws creds");
        std::fs::write(home.join(".dsh/.credentials.yaml"), b"creds").expect("write dsh creds");
        std::fs::write(home.join(".gnupg/pubring.kbx"), b"gpg").expect("write gpg");
        std::fs::write(home.join(".kube/config"), b"kube").expect("write kube config");
        std::fs::create_dir_all(home.join("projects")).expect("create projects dir");

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        let policy = NodePolicy {
            workspace: base.clone(),
            ..NodePolicy::default()
        };
        for path in [
            home.join(".ssh"),
            home.join(".ssh/id_rsa"),
            home.join(".aws/credentials"),
            home.join(".dsh/.credentials.yaml"),
            home.join(".gnupg/pubring.kbx"),
            home.join(".kube/config"),
        ] {
            let error = policy.check_read(&path).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {} to be blocked: {error}",
                path.display()
            );
        }

        // The home dir itself and unrelated subdirectories stay readable.
        assert!(policy.check_read(&home).is_ok());
        assert!(policy.check_read(&home.join("projects/main.rs")).is_ok());

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_path_checked_rejects_sensitive_targets() {
        let base = std::env::temp_dir().join(format!("rhm-policy-resolve-{}", std::process::id()));
        let policy = NodePolicy {
            workspace: base.join("ws"),
            ..NodePolicy::default()
        };
        // Ordinary paths keep resolving (covered by the fs_tools/shares
        // lifecycle suites); every sensitive spelling must be refused.
        for raw in [
            "orchestrator.json",
            ".mcp_token",
            ".mcp_password_hash",
            "state/.tsnet-state/tailscaled.state",
            // `..` traversal into a config-style directory name is blocked too.
            "../remote-harness-mcp/gdrive_token.json",
            "sub/RemoteHarnessMCP/config.json",
        ] {
            let error = policy.resolve_path_checked(raw).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {raw} to be blocked: {error}"
            );
        }
    }

    // ------------------------------------------------------------------
    // SEC-12: hardened git protection
    // ------------------------------------------------------------------

    #[test]
    fn git_pointer_files_are_protected() {
        // A regular `.git` file is the gitdir pointer a worktree or submodule
        // uses; writing one hijacks the repository metadata.
        assert!(is_protected_git_path(Path::new("/repo/.git")));
        assert!(is_protected_git_path(Path::new("/repo/sub/.GIT")));
        assert!(is_protected_git_path(Path::new("/repo/sub/../.git")));
        // Ordinary git-adjacent names stay writable.
        assert!(!is_protected_git_path(Path::new("/repo/.gitignore")));
        assert!(!is_protected_git_path(Path::new("/repo/.gitkeep")));
        assert!(!is_protected_git_path(Path::new("/repo/git")));
    }

    #[test]
    fn git_submodule_and_worktree_metadata_are_protected() {
        // `.git/modules/*/hooks`, including hook dirs nested deeper.
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/a/b/hooks/x"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.GIT/Modules/sub/Hooks/pre-commit"
        )));
        // `.git/modules/*/config` and `config.worktree` (SEC-12); submodule
        // configs reach the same git config parser as the main repository.
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/config"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/config.worktree"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/a/b/CONFIG.WORKTREE"
        )));
        // `.git/worktrees/**/config`, `config.worktree`, `hooks`, and the
        // `commondir`/`gitdir` links into the shared repository metadata.
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/config"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/WT-2/CONFIG"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/config.worktree"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/w/config"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/commondir"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/gitdir"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.GIT/Worktrees/WT-2/CommonDir"
        )));
        // `.git/commondir`/`.git/gitdir` and the same links in submodule
        // metadata are protected as well.
        assert!(is_protected_git_path(Path::new("/repo/.git/commondir")));
        assert!(is_protected_git_path(Path::new("/repo/.git/gitdir")));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/commondir"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/gitdir"
        )));
        // Other `.git` internals stay writable.
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/objects/abc"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/modules/sub/config.bak"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/HEAD"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/index.lock"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/config.worktree.bak"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/worktrees/wt-1/gitdir.bak"
        )));
        assert!(!is_protected_git_path(Path::new(
            "/repo/.git/commondir.bak"
        )));
    }

    #[test]
    fn check_write_blocks_extended_git_targets_and_raw_evasions() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        for target in [
            "workspace/.git",
            "workspace/.git/config.worktree",
            "workspace/.git/commondir",
            "workspace/.git/gitdir",
            "workspace/.git/modules/sub/hooks/pre-commit",
            "workspace/.git/modules/sub/config",
            "workspace/.git/modules/sub/config.worktree",
            "workspace/.git/modules/sub/commondir",
            "workspace/.git/modules/sub/gitdir",
            "workspace/.git/worktrees/wt/config",
            "workspace/.git/worktrees/wt/config.worktree",
            "workspace/.git/worktrees/wt/hooks/pre-commit",
            "workspace/.git/worktrees/wt/commondir",
            "workspace/.git/worktrees/wt/gitdir",
        ] {
            let error = policy.check_write(Path::new(target), None).unwrap_err();
            assert!(
                error.contains("protected git path"),
                "expected {target} to be protected: {error}"
            );
        }

        // The raw caller string is checked too: a benign resolved target
        // paired with a `.git` pointer raw path is still refused.
        let error = policy
            .check_write(Path::new("workspace/ok.txt"), Some("repo/.git"))
            .unwrap_err();
        assert!(error.contains("protected git path"), "{error}");
        let error = policy
            .check_write(
                Path::new("workspace/ok.txt"),
                Some("repo/.git/worktrees/wt/config"),
            )
            .unwrap_err();
        assert!(error.contains("protected git path"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_contains_compares_components_case_insensitively() {
        assert!(!path_contains(
            Path::new(r"C:\foo"),
            Path::new(r"C:\foobar")
        ));
        assert!(path_contains(
            Path::new(r"C:\foo"),
            Path::new(r"C:\Foo\Bar")
        ));
        assert!(path_contains(
            Path::new(r"C:\foo"),
            Path::new(r"\\?\C:\FOO\bar")
        ));
        assert!(path_contains(
            Path::new(r"\\?\C:\foo"),
            Path::new(r"C:\Foo\bar")
        ));
        assert!(!path_contains(Path::new(r"C:\foo"), Path::new(r"C:\bar")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_write_roots_accept_case_insensitive_missing_subdirs() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-write-roots-{}-{unique}",
            std::process::id()
        ));
        let allowed = base.join("Allowed");
        std::fs::create_dir_all(&allowed).expect("create allowed root");

        let policy = NodePolicy {
            workspace: base.clone(),
            write_roots: vec![allowed.clone()],
            ..NodePolicy::default()
        };
        // `allowed` differs in case from the real directory and `Missing` does
        // not exist yet; canonicalize_lossy preserves that missing tail.
        let target = base.join("allowed").join("Missing").join("file.txt");
        let result = policy.check_write(&target, None);

        let _ = std::fs::remove_dir_all(&base);
        assert!(result.is_ok(), "expected write root match, got {result:?}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_git_path_evasions_are_detected() {
        assert!(is_protected_git_path(Path::new(
            r"C:\repo\.git\config::$DATA"
        )));
        assert!(is_protected_git_path(Path::new(r"C:\repo\.git\config.")));
        assert!(is_protected_git_path(Path::new(
            r"C:\repo\.git\hooks.\pre-commit"
        )));
    }

    #[cfg(windows)]
    #[test]
    fn windows_sensitive_reads_are_case_insensitive() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-sens-win-{}-{unique}",
            std::process::id()
        ));
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        let policy = NodePolicy {
            workspace: base.clone(),
            ..NodePolicy::default()
        };
        for path in [
            home.join(".SSH/id_rsa"),
            base.join("REMOTEHARNESSMCP/config.json"),
            base.join("nested/.TsNet-State/state.json"),
        ] {
            let error = policy.check_read(&path).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {} to be blocked case-insensitively: {error}",
                path.display()
            );
        }

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_sensitive_reads_strip_ads_and_trailing_dots() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-sens-ads-{}-{unique}",
            std::process::id()
        ));
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("create ssh dir");
        std::fs::write(home.join(".ssh/id_rsa"), b"key").expect("write key");

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        let policy = NodePolicy {
            workspace: base.clone(),
            ..NodePolicy::default()
        };
        // Win32 silently drops trailing dots/spaces and NTFS alternate data
        // streams, so these paths reach the real `.ssh` directory even though
        // their raw components differ from it (SEC-05).
        for path in [
            home.join(".ssh./id_rsa"),
            home.join(".ssh::$INDEX_ALLOCATION/id_rsa"),
        ] {
            let error = policy.check_read(&path).unwrap_err();
            assert!(
                error.contains("sensitive path"),
                "expected {} to be blocked despite NTFS normalization: {error}",
                path.display()
            );
        }

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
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

    #[test]
    fn sensitive_home_dirs_protects_symlinked_renamed_target() {
        let _guard = TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "rhm-policy-renamed-ssh-{}-{unique}",
            std::process::id()
        ));
        let home = base.join("home");
        let renamed_target = base.join("opt").join("my-keys");
        let renamed_key = renamed_target.join("id_rsa");
        let unrelated = base.join("work").join("readme.txt");
        std::fs::create_dir_all(&home).expect("create fake home");
        std::fs::create_dir_all(&renamed_target).expect("create renamed target dir");
        std::fs::write(&renamed_key, b"key").expect("write key");
        std::fs::create_dir_all(unrelated.parent().expect("work parent")).expect("create work dir");
        std::fs::write(&unrelated, b"ok").expect("write unrelated file");

        assert!(
            create_dir_link(&renamed_target, &home.join(".ssh")),
            "create symlink/junction from ~/.ssh to renamed target"
        );

        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", home.as_os_str());
        std::env::set_var("USERPROFILE", home.as_os_str());

        let policy = NodePolicy {
            workspace: base.clone(),
            ..NodePolicy::default()
        };

        // Direct path into the renamed canonical target lacks a `.ssh`
        // component, so the fast path must still check `renamed_canonical_dirs`.
        let canonical_target = canonicalize_lossy(&renamed_target);
        let canonical_key = canonicalize_lossy(&renamed_key);
        assert!(is_sensitive_read_path(&renamed_target));
        assert!(is_sensitive_read_path(&renamed_key));
        assert!(is_sensitive_read_path_fast(&canonical_target, false));
        assert!(is_sensitive_read_path_fast(&canonical_key, false));
        let error = policy.check_read(&renamed_key).unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        assert!(!is_sensitive_read_path(&unrelated));
        assert!(!is_sensitive_read_path_fast(&unrelated, false));

        restore_env("HOME", previous_home);
        restore_env("USERPROFILE", previous_profile);
        let _ = std::fs::remove_dir_all(&base);
    }
}
