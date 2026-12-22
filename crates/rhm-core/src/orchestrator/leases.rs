//! In-memory Scoped Write-Lease manager for Orchestrator Mode (`enforcement_mode = "lease"`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::orchestrator::config::now_unix_ms;
use crate::policy::{canonicalize_lossy, normalize_lexically, path_contains};

pub const DEFAULT_LEASE_TTL_SEC: u64 = 600;
pub const MIN_LEASE_TTL_SEC: u64 = 30;
pub const MAX_LEASE_TTL_SEC: u64 = 3600;
pub const MAX_ACTIVE_LEASES: usize = 128;

/// Short-lived scoped write lease issued to a native-model subagent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteLease {
    pub lease_id: String,
    pub label: String,
    pub scope_paths: Vec<String>,
    pub allow_shell: bool,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    #[serde(skip)]
    expires_at_instant: Option<Instant>,
}

/// Thread-safe in-memory store for active [`WriteLease`] grants.
#[derive(Debug, Default)]
pub struct LeaseManager {
    leases: Mutex<BTreeMap<String, WriteLease>>,
}

impl LeaseManager {
    pub fn new() -> Self {
        Self {
            leases: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock_leases(&self) -> MutexGuard<'_, BTreeMap<String, WriteLease>> {
        self.leases
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Mint a new scoped write lease.
    ///
    /// `ttl_sec` defaults to `600` seconds and is clamped to `30..=3600`.
    pub fn create(
        &self,
        label: impl Into<String>,
        scope_paths: Vec<String>,
        allow_shell: bool,
        ttl_sec: Option<u64>,
    ) -> Result<WriteLease, String> {
        let now = now_unix_ms();
        let ttl = ttl_sec
            .unwrap_or(DEFAULT_LEASE_TTL_SEC)
            .clamp(MIN_LEASE_TTL_SEC, MAX_LEASE_TTL_SEC);
        self.create_at(label, scope_paths, allow_shell, ttl, now)
    }

    pub(crate) fn create_at(
        &self,
        label: impl Into<String>,
        scope_paths: Vec<String>,
        allow_shell: bool,
        ttl_sec: u64,
        now_ms: u64,
    ) -> Result<WriteLease, String> {
        self.create_at_with_instant(
            label,
            scope_paths,
            allow_shell,
            ttl_sec,
            now_ms,
            Instant::now(),
        )
    }

    pub(crate) fn create_at_with_instant(
        &self,
        label: impl Into<String>,
        scope_paths: Vec<String>,
        allow_shell: bool,
        ttl_sec: u64,
        now_ms: u64,
        now_instant: Instant,
    ) -> Result<WriteLease, String> {
        let raw_label = label.into();
        let cleaned_label = {
            let trimmed = raw_label.trim();
            if trimmed.is_empty() {
                "subagent".to_string()
            } else {
                trimmed.to_string()
            }
        };

        let mut cleaned_scopes = Vec::with_capacity(scope_paths.len());
        for raw_scope in scope_paths {
            let trimmed = raw_scope.trim();
            if trimmed.is_empty() {
                return Err("scope_paths entries must be non-empty strings".to_string());
            }
            cleaned_scopes.push(trimmed.to_string());
        }

        let ttl_clamped = ttl_sec.clamp(MIN_LEASE_TTL_SEC, MAX_LEASE_TTL_SEC);
        let expires_at_unix_ms = now_ms.saturating_add(ttl_clamped.saturating_mul(1000));
        let expires_at_instant = now_instant.checked_add(Duration::from_secs(ttl_clamped));

        let mut map = self.lock_leases();
        prune_expired_locked(&mut map, now_ms, now_instant);
        if map.len() >= MAX_ACTIVE_LEASES {
            return Err(format!(
                "maximum active write leases ({MAX_ACTIVE_LEASES}) reached; revoke or wait for existing leases to expire"
            ));
        }

        let lease_id = next_lease_id(&map);
        let lease = WriteLease {
            lease_id: lease_id.clone(),
            label: cleaned_label,
            scope_paths: cleaned_scopes,
            allow_shell,
            created_at_unix_ms: now_ms,
            expires_at_unix_ms,
            expires_at_instant,
        };
        map.insert(lease_id, lease.clone());
        Ok(lease)
    }

    /// List all non-expired leases ordered by creation time.
    pub fn list(&self) -> Vec<WriteLease> {
        self.list_at(now_unix_ms())
    }

    pub(crate) fn list_at(&self, now_ms: u64) -> Vec<WriteLease> {
        self.list_at_with_instant(now_ms, Instant::now())
    }

    pub(crate) fn list_at_with_instant(
        &self,
        now_ms: u64,
        now_instant: Instant,
    ) -> Vec<WriteLease> {
        let mut map = self.lock_leases();
        prune_expired_locked(&mut map, now_ms, now_instant);
        let mut out: Vec<WriteLease> = map.values().cloned().collect();
        out.sort_by(|a, b| {
            a.created_at_unix_ms
                .cmp(&b.created_at_unix_ms)
                .then_with(|| a.lease_id.cmp(&b.lease_id))
        });
        out
    }

    /// Revoke a single lease by ID, returning it if it existed and was active.
    pub fn revoke(&self, lease_id: &str) -> Option<WriteLease> {
        self.revoke_at(lease_id, now_unix_ms())
    }

    pub(crate) fn revoke_at(&self, lease_id: &str, now_ms: u64) -> Option<WriteLease> {
        let trimmed = lease_id.trim();
        let mut map = self.lock_leases();
        prune_expired_locked(&mut map, now_ms, Instant::now());
        if trimmed.is_empty() {
            return None;
        }
        map.remove(trimmed)
    }

    /// Revoke all active leases, returning the number of non-expired leases removed.
    pub fn revoke_all(&self) -> usize {
        self.revoke_all_at(now_unix_ms())
    }

    pub(crate) fn revoke_all_at(&self, now_ms: u64) -> usize {
        let mut map = self.lock_leases();
        prune_expired_locked(&mut map, now_ms, Instant::now());
        let count = map.len();
        map.clear();
        count
    }

    /// Count currently active (non-expired) leases.
    pub fn active_count(&self) -> usize {
        self.active_count_at(now_unix_ms())
    }

    pub(crate) fn active_count_at(&self, now_ms: u64) -> usize {
        self.active_count_at_with_instant(now_ms, Instant::now())
    }

    pub(crate) fn active_count_at_with_instant(&self, now_ms: u64, now_instant: Instant) -> usize {
        let mut map = self.lock_leases();
        prune_expired_locked(&mut map, now_ms, now_instant);
        map.len()
    }

    /// Validate a lease against target paths, shell permission, and workspace root.
    pub fn validate(
        &self,
        lease_id: &str,
        target_paths: &[PathBuf],
        is_shell: bool,
        workspace: &Path,
    ) -> Result<WriteLease, String> {
        self.validate_at(lease_id, target_paths, is_shell, workspace, now_unix_ms())
    }

    pub(crate) fn validate_at(
        &self,
        lease_id: &str,
        target_paths: &[PathBuf],
        is_shell: bool,
        workspace: &Path,
        now_ms: u64,
    ) -> Result<WriteLease, String> {
        self.validate_at_with_instant(
            lease_id,
            target_paths,
            is_shell,
            workspace,
            now_ms,
            Instant::now(),
        )
    }

    pub(crate) fn validate_at_with_instant(
        &self,
        lease_id: &str,
        target_paths: &[PathBuf],
        is_shell: bool,
        workspace: &Path,
        now_ms: u64,
        now_instant: Instant,
    ) -> Result<WriteLease, String> {
        let trimmed = lease_id.trim();
        if trimmed.is_empty() {
            return Err("lease_id is required".to_string());
        }

        let lease = {
            let mut map = self.lock_leases();
            prune_expired_locked(&mut map, now_ms, now_instant);
            map.get(trimmed)
                .cloned()
                .ok_or_else(|| format!("invalid or expired write lease '{trimmed}'"))?
        };

        if is_shell && !lease.allow_shell {
            return Err(format!(
                "write lease '{}' does not permit shell execution (allow_shell=false)",
                lease.lease_id
            ));
        }

        let resolved_scopes: Vec<PathBuf> = if lease.scope_paths.is_empty() {
            vec![resolve_against_workspace(workspace, Path::new("."))]
        } else {
            lease
                .scope_paths
                .iter()
                .map(|raw| resolve_against_workspace(workspace, Path::new(raw)))
                .collect()
        };

        for target in target_paths {
            let resolved_target = resolve_against_workspace(workspace, target);
            let in_scope = resolved_scopes
                .iter()
                .any(|root| path_contains(root, &resolved_target));
            if !in_scope {
                let scope_desc = if lease.scope_paths.is_empty() {
                    "<workspace>".to_string()
                } else {
                    lease.scope_paths.join(", ")
                };
                return Err(format!(
                    "path '{}' is outside write lease '{}' scope [{}]",
                    resolved_target.display(),
                    lease.lease_id,
                    scope_desc
                ));
            }
        }

        Ok(lease)
    }
}

fn prune_expired_locked(map: &mut BTreeMap<String, WriteLease>, now_ms: u64, now_instant: Instant) {
    map.retain(|_, lease| {
        lease.expires_at_unix_ms > now_ms
            && lease
                .expires_at_instant
                .is_none_or(|exp| now_instant < exp)
    });
}

fn next_lease_id(existing: &BTreeMap<String, WriteLease>) -> String {
    loop {
        let candidate = format!("lease-{}", Uuid::new_v4().simple());
        if !existing.contains_key(&candidate) {
            return candidate;
        }
    }
}

fn resolve_against_workspace(workspace: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let lexical = normalize_lexically(&joined);
    canonicalize_lossy(&lexical)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rhm-lease-{label}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn create_clamps_ttl_and_generates_csprng_lease_ids() {
        let mgr = LeaseManager::new();
        let short = mgr
            .create_at("worker-a", vec!["src".to_string()], false, 5, 1_000)
            .unwrap();
        assert!(short.lease_id.starts_with("lease-"));
        assert_eq!(short.lease_id.len(), "lease-".len() + 32);
        assert!(short.lease_id["lease-".len()..]
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        assert_eq!(short.expires_at_unix_ms, 1_000 + MIN_LEASE_TTL_SEC * 1000);

        let long = mgr.create_at("  ", vec![], true, 99_999, 2_000).unwrap();
        assert_eq!(long.label, "subagent");
        assert_eq!(long.expires_at_unix_ms, 2_000 + MAX_LEASE_TTL_SEC * 1000);
        assert_ne!(short.lease_id, long.lease_id);

        let default_ttl = mgr.create("worker-c", vec![], false, None).unwrap();
        assert_eq!(
            default_ttl.expires_at_unix_ms - default_ttl.created_at_unix_ms,
            DEFAULT_LEASE_TTL_SEC * 1000
        );
    }

    #[test]
    fn create_rejects_blank_scope_entries() {
        let mgr = LeaseManager::new();
        let err = mgr
            .create(
                "worker",
                vec!["src".to_string(), "   ".to_string()],
                false,
                None,
            )
            .unwrap_err();
        assert!(err.contains("non-empty"));
    }

    #[test]
    fn ttl_expiry_auto_prunes_on_every_operation() {
        let dir = TempDir::new("ttl");
        let mgr = LeaseManager::new();
        let l1 = mgr.create_at("short", vec![], false, 30, 10_000).unwrap();
        let l2 = mgr.create_at("long", vec![], false, 600, 10_000).unwrap();

        assert_eq!(mgr.active_count_at(20_000), 2);
        assert_eq!(mgr.list_at(20_000).len(), 2);

        // At 10_000 + 30_000 = 40_000 ms, l1 expires while l2 stays active.
        assert_eq!(mgr.active_count_at(40_000), 1);
        let remaining = mgr.list_at(40_000);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].lease_id, l2.lease_id);

        let err = mgr
            .validate_at(
                &l1.lease_id,
                &[dir.path.join("a.txt")],
                false,
                &dir.path,
                40_000,
            )
            .unwrap_err();
        assert!(err.contains("invalid or expired"));
        assert!(mgr.revoke_at(&l1.lease_id, 40_000).is_none());
    }

    #[test]
    fn scope_paths_allow_inside_and_reject_outside_or_traversal() {
        let dir = TempDir::new("scope");
        fs::create_dir_all(dir.path.join("crates/core/src")).unwrap();
        fs::create_dir_all(dir.path.join("crates/core_extra")).unwrap();
        fs::create_dir_all(dir.path.join("secret")).unwrap();

        let mgr = LeaseManager::new();
        let lease = mgr
            .create(
                "core-worker",
                vec!["crates/core".to_string(), "README.md".to_string()],
                false,
                Some(300),
            )
            .unwrap();

        // Inside allowed directory and exact file match
        assert!(mgr
            .validate(
                &lease.lease_id,
                &[
                    dir.path.join("crates/core/src/lib.rs"),
                    dir.path.join("README.md")
                ],
                false,
                &dir.path,
            )
            .is_ok());

        // Relative target path inside scope also works
        assert!(mgr
            .validate(
                &lease.lease_id,
                &[PathBuf::from("crates/core/new_file.rs")],
                false,
                &dir.path,
            )
            .is_ok());

        // Sibling prefix trick (crates/core_extra vs crates/core) must be rejected
        let err_sibling = mgr
            .validate(
                &lease.lease_id,
                &[dir.path.join("crates/core_extra/lib.rs")],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_sibling.contains("outside write lease"));

        // Path traversal escaping scope (`..`) must be rejected
        let err_traversal = mgr
            .validate(
                &lease.lease_id,
                &[dir.path.join("crates/core/../../secret/key.txt")],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_traversal.contains("outside write lease"));

        let err_rel_traversal = mgr
            .validate(
                &lease.lease_id,
                &[PathBuf::from("../../outside.txt")],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_rel_traversal.contains("outside write lease"));

        // Partial batch: one valid path + one invalid path -> rejected
        let err_partial = mgr
            .validate(
                &lease.lease_id,
                &[
                    dir.path.join("crates/core/src/lib.rs"),
                    dir.path.join("secret/key.txt"),
                ],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_partial.contains("outside write lease"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_scope_paths_compare_case_insensitively() {
        let dir = TempDir::new("win-case");
        fs::create_dir_all(dir.path.join("Src")).unwrap();

        let mgr = LeaseManager::new();
        let lease = mgr
            .create("win-worker", vec!["SRC".to_string()], false, Some(120))
            .unwrap();

        assert!(mgr
            .validate(
                &lease.lease_id,
                &[dir.path.join("src").join("Main.rs")],
                false,
                &dir.path,
            )
            .is_ok());
    }

    #[test]
    fn allow_shell_gates_shell_calls_and_revoke_removes_leases() {
        let dir = TempDir::new("shell");
        let mgr = LeaseManager::new();

        let no_shell = mgr.create("edit-only", vec![], false, Some(120)).unwrap();
        let err = mgr
            .validate(
                &no_shell.lease_id,
                std::slice::from_ref(&dir.path),
                true,
                &dir.path,
            )
            .unwrap_err();
        assert!(err.contains("allow_shell=false"));

        // File ops succeed on no_shell lease
        assert!(mgr
            .validate(
                &no_shell.lease_id,
                &[dir.path.join("a.txt")],
                false,
                &dir.path
            )
            .is_ok());

        let with_shell = mgr.create("shell-ok", vec![], true, Some(120)).unwrap();
        assert!(mgr
            .validate(
                &with_shell.lease_id,
                std::slice::from_ref(&dir.path),
                true,
                &dir.path
            )
            .is_ok());

        assert_eq!(mgr.active_count(), 2);
        assert!(mgr.revoke(&no_shell.lease_id).is_some());
        assert_eq!(mgr.active_count(), 1);
        assert!(mgr
            .validate(
                &no_shell.lease_id,
                &[dir.path.join("a.txt")],
                false,
                &dir.path
            )
            .is_err());

        assert_eq!(mgr.revoke_all(), 1);
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn empty_scope_paths_allows_workspace_and_rejects_outside() {
        let dir = TempDir::new("ws-boundary");
        let outside_dir = TempDir::new("ws-outside");
        fs::create_dir_all(dir.path.join("sub")).unwrap();

        let mgr = LeaseManager::new();
        let lease = mgr.create("ws-worker", vec![], false, Some(120)).unwrap();

        // Paths inside workspace (relative and absolute) succeed.
        assert!(mgr
            .validate(
                &lease.lease_id,
                &[PathBuf::from("sub/file.txt"), dir.path.join("root.txt"),],
                false,
                &dir.path,
            )
            .is_ok());

        // Relative traversal outside workspace is rejected.
        let err_rel = mgr
            .validate(
                &lease.lease_id,
                &[PathBuf::from("../outside.txt")],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_rel.contains("outside write lease"));

        // Absolute path outside workspace is rejected.
        let err_abs = mgr
            .validate(
                &lease.lease_id,
                &[outside_dir.path.join("escape.txt")],
                false,
                &dir.path,
            )
            .unwrap_err();
        assert!(err_abs.contains("outside write lease"));
    }

    #[test]
    fn create_enforces_max_active_leases_cap() {
        let mgr = LeaseManager::new();
        for i in 0..MAX_ACTIVE_LEASES {
            mgr.create_at(format!("worker-{i}"), vec![], false, 30, 1_000)
                .unwrap();
        }
        assert_eq!(mgr.active_count_at(1_000), MAX_ACTIVE_LEASES);

        let err = mgr
            .create_at("overflow", vec![], false, 30, 1_000)
            .unwrap_err();
        assert!(err.contains("maximum active write leases"));

        // Once existing leases expire (at 1_000 + 30_000 = 31_000 ms), pruning frees capacity.
        let renewed = mgr
            .create_at("after-expiry", vec![], false, 30, 31_000)
            .unwrap();
        assert_eq!(mgr.active_count_at(31_000), 1);
        assert!(mgr.revoke_at(&renewed.lease_id, 31_000).is_some());
    }

    #[test]
    fn monotonic_expiry_prevents_wall_clock_rollback_and_skips_serde() {
        let dir = TempDir::new("mono");
        let mgr = LeaseManager::new();
        let t0_instant = Instant::now();
        let lease = mgr
            .create_at_with_instant("clock-test", vec![], false, 30, 100_000, t0_instant)
            .unwrap();

        // JSON serialization omits the internal monotonic instant while preserving expires_at_unix_ms.
        let json_val = serde_json::to_value(&lease).unwrap();
        assert_eq!(json_val["expires_at_unix_ms"], 130_000);
        assert!(json_val.get("expires_at_instant").is_none());

        // Before monotonic expiry (e.g. +29s), lease is valid.
        assert!(mgr
            .validate_at_with_instant(
                &lease.lease_id,
                &[dir.path.join("a.txt")],
                false,
                &dir.path,
                129_000,
                t0_instant + Duration::from_secs(29),
            )
            .is_ok());

        // Even if the system wall clock rolls backward (50_000 < 130_000),
        // monotonic expiry at +30s invalidates and prunes the lease.
        let err = mgr
            .validate_at_with_instant(
                &lease.lease_id,
                &[dir.path.join("a.txt")],
                false,
                &dir.path,
                50_000,
                t0_instant + Duration::from_secs(30),
            )
            .unwrap_err();
        assert!(err.contains("invalid or expired"));
        assert_eq!(
            mgr.active_count_at_with_instant(50_000, t0_instant + Duration::from_secs(30)),
            0
        );
    }
}
