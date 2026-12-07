//! Optional 2FA password gate, rate limiting, and web dashboard session store.
//!
//! Uses a self-contained FIPS 180-4 SHA-256 implementation and OS-CSPRNG
//! `uuid::Uuid::new_v4()` so no extra Cargo dependencies are required.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use uuid::Uuid;

const HASH_PREFIX: &str = "v1";
const HASH_ITERATIONS: u32 = 100_000;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;

const DEFAULT_MAX_FAILURES: usize = 5;
const DEFAULT_RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_KEYS: usize = 1024;

pub const MAX_WEB_SESSIONS: usize = 64;
pub const WEB_SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

// ---------------------------------------------------------------------------
// Constant-time comparison & pure-Rust SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------

/// Constant-time byte comparison to prevent timing side channels.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= *a ^ *b;
    }
    diff == 0
}

fn sha256_digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Generate 32 uniformly distributed CSPRNG bytes by hashing three UUID v4 values.
fn random_bytes_32() -> [u8; 32] {
    let mut raw = [0u8; 48];
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[32..48].copy_from_slice(Uuid::new_v4().as_bytes());
    sha256_digest(&raw)
}

fn derive_stretched_hash(salt: &[u8; SALT_LEN], password: &str) -> [u8; HASH_LEN] {
    let mut init = Vec::with_capacity(SALT_LEN + password.len());
    init.extend_from_slice(salt);
    init.extend_from_slice(password.as_bytes());
    let mut state = sha256_digest(&init);

    let mut buf = [0u8; SALT_LEN + HASH_LEN];
    buf[..SALT_LEN].copy_from_slice(salt);
    for _ in 1..HASH_ITERATIONS {
        buf[SALT_LEN..].copy_from_slice(&state);
        state = sha256_digest(&buf);
    }
    state
}

/// Hash a password with a fresh 16-byte random salt and 100,000 stretched SHA-256 rounds.
///
/// Format: `v1:<32-hex-salt>:<64-hex-hash>`.
pub fn hash_password(password: &str) -> String {
    let rand = random_bytes_32();
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&rand[..SALT_LEN]);
    let digest = derive_stretched_hash(&salt, password);
    format!(
        "{HASH_PREFIX}:{}:{}",
        hex_encode(&salt),
        hex_encode(&digest)
    )
}

/// Verify a candidate password against a `v1:<32-hex-salt>:<64-hex-hash>` string.
pub fn verify_password_hash(password: &str, encoded: &str) -> bool {
    let mut parts = encoded.trim().split(':');
    let Some(version) = parts.next() else {
        return false;
    };
    let Some(salt_hex) = parts.next() else {
        return false;
    };
    let Some(hash_hex) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || version != HASH_PREFIX {
        return false;
    }
    if salt_hex.len() != SALT_LEN * 2 || hash_hex.len() != HASH_LEN * 2 {
        return false;
    }
    let Some(salt_vec) = hex_decode(salt_hex) else {
        return false;
    };
    let Some(expected_vec) = hex_decode(hash_hex) else {
        return false;
    };
    let Ok(salt): Result<[u8; SALT_LEN], _> = salt_vec.try_into() else {
        return false;
    };
    let actual = derive_stretched_hash(&salt, password);
    constant_time_eq(&actual, &expected_vec)
}

fn is_valid_hash_format(encoded: &str) -> bool {
    let mut parts = encoded.trim().split(':');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(v), Some(s), Some(h), None)
            if v == HASH_PREFIX
                && s.len() == SALT_LEN * 2
                && h.len() == HASH_LEN * 2
                && hex_decode(s).is_some()
                && hex_decode(h).is_some()
    )
}

// ---------------------------------------------------------------------------
// PasswordStore
// ---------------------------------------------------------------------------

struct PasswordStoreInner {
    file_path: Option<PathBuf>,
    hash: Option<String>,
}

/// Thread-safe store for the optional 2FA password hash.
pub struct PasswordStore {
    inner: Mutex<PasswordStoreInner>,
}

impl PasswordStore {
    /// Load persisted hash from `<token_file_parent>/.mcp_password_hash`, then
    /// apply `RHM_PASSWORD` / `RHM_2FA_PASSWORD` env override in memory if set.
    pub fn load(token_file: &Path) -> Self {
        let file_path = password_hash_path_for(token_file);
        let env_password = std::env::var("RHM_PASSWORD")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var("RHM_2FA_PASSWORD")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
        Self::load_with_env(file_path, env_password.as_deref())
    }

    /// Create an in-memory-only password store (no disk file, no env check).
    pub fn in_memory() -> Self {
        Self {
            inner: Mutex::new(PasswordStoreInner {
                file_path: None,
                hash: None,
            }),
        }
    }

    /// Load from an explicit hash file path with an optional env password override.
    pub fn load_with_env(file_path: Option<PathBuf>, env_password: Option<&str>) -> Self {
        let mut hash = file_path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_hash_format(s));

        if let Some(pw) = env_password.filter(|pw| !pw.is_empty()) {
            // Activate env password in memory without overwriting user file.
            hash = Some(hash_password(pw));
        }

        Self {
            inner: Mutex::new(PasswordStoreInner { file_path, hash }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.hash.is_some()
    }

    pub fn verify(&self, password: &str) -> bool {
        let hash = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.hash.clone()
        };
        match hash {
            Some(ref encoded) => verify_password_hash(password, encoded),
            None => false,
        }
    }

    pub fn set_password(&self, password: &str) -> Result<(), String> {
        if password.trim().is_empty() {
            return Err("password must not be empty".to_string());
        }
        let encoded = hash_password(password);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(ref path) = guard.file_path {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|err| {
                    format!("failed to create directory for password file: {err}")
                })?;
            }
            std::fs::write(path, format!("{encoded}\n"))
                .map_err(|err| format!("failed to write password hash file: {err}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perms = std::fs::Permissions::from_mode(0o600);
                std::fs::set_permissions(path, perms).map_err(|err| {
                    format!("failed to set 0600 permissions on password file: {err}")
                })?;
            }
        }

        guard.hash = Some(encoded);
        Ok(())
    }

    pub fn clear_password(&self) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(ref path) = guard.file_path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!("failed to remove password hash file: {err}"));
                }
            }
        }

        guard.hash = None;
        Ok(())
    }
}

fn password_hash_path_for(token_file: &Path) -> Option<PathBuf> {
    if token_file.as_os_str().is_empty() {
        return None;
    }
    let parent = token_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(parent.join(".mcp_password_hash"))
}

// ---------------------------------------------------------------------------
// AuthRateLimiter
// ---------------------------------------------------------------------------

/// Sliding-window failed-attempt rate limiter (max 5 failures per 60s window).
pub struct AuthRateLimiter {
    max_failures: usize,
    window: Duration,
    attempts: Mutex<HashMap<String, Vec<Instant>>>,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthRateLimiter {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_FAILURES, DEFAULT_RATE_WINDOW)
    }

    pub fn with_limits(max_failures: usize, window: Duration) -> Self {
        Self {
            max_failures: max_failures.max(1),
            window,
            attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Check whether `key` is currently locked out.
    /// Returns `Err(retry_after_secs)` if locked out.
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut map = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entries) = map.get_mut(key) else {
            return Ok(());
        };
        entries.retain(|ts| now.saturating_duration_since(*ts) < self.window);
        if entries.len() >= self.max_failures {
            let oldest = entries[0];
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = self.window.saturating_sub(elapsed).as_secs().max(1);
            return Err(retry_after);
        }
        if entries.is_empty() {
            map.remove(key);
        }
        Ok(())
    }

    /// Record a failed attempt for `key`.
    /// Returns `Err(retry_after_secs)` if the failure triggers lockout.
    pub fn record_failure(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut map = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= MAX_RATE_LIMIT_KEYS && !map.contains_key(key) {
            map.retain(|_, entries| {
                entries.retain(|ts| now.saturating_duration_since(*ts) < self.window);
                !entries.is_empty()
            });
            // Enforce a strict cap even when all keys are within the active window
            // so spoofed/distributed attempts cannot grow the map without bound.
            while map.len() >= MAX_RATE_LIMIT_KEYS {
                let oldest_key = map
                    .iter()
                    .min_by_key(|(_, entries)| entries.last().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone());
                match oldest_key {
                    Some(k) => {
                        map.remove(&k);
                    }
                    None => break,
                }
            }
        }
        let entries = map.entry(key.to_string()).or_default();
        entries.retain(|ts| now.saturating_duration_since(*ts) < self.window);
        entries.push(now);
        if entries.len() >= self.max_failures {
            let oldest = entries[0];
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = self.window.saturating_sub(elapsed).as_secs().max(1);
            return Err(retry_after);
        }
        Ok(())
    }

    /// Clear recorded failures for `key` after a successful authentication.
    pub fn record_success(&self, key: &str) {
        let mut map = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(key);
    }
}

// ---------------------------------------------------------------------------
// WebSessionStore
// ---------------------------------------------------------------------------

struct WebSession {
    created_at: Instant,
}

/// Bounded in-memory store for Web Dashboard session cookies (64 max, 12h TTL).
pub struct WebSessionStore {
    max_sessions: usize,
    ttl: Duration,
    sessions: Mutex<HashMap<String, WebSession>>,
}

impl Default for WebSessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSessionStore {
    pub fn new() -> Self {
        Self::with_limits(MAX_WEB_SESSIONS, WEB_SESSION_TTL)
    }

    pub fn with_limits(max_sessions: usize, ttl: Duration) -> Self {
        Self {
            max_sessions: max_sessions.max(1),
            ttl,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Create a new 32-byte (64-hex) random session ID.
    pub fn create(&self) -> String {
        let now = Instant::now();
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        map.retain(|_, session| now.saturating_duration_since(session.created_at) < self.ttl);

        while map.len() >= self.max_sessions {
            let oldest = map
                .iter()
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(id) => {
                    map.remove(&id);
                }
                None => break,
            }
        }

        let id = loop {
            let candidate = hex_encode(&random_bytes_32());
            if !map.contains_key(&candidate) {
                break candidate;
            }
        };

        map.insert(id.clone(), WebSession { created_at: now });
        id
    }

    /// Return `true` when `id` corresponds to a live, non-expired session.
    pub fn validate(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(session) = map.get(id) else {
            return false;
        };
        if now.saturating_duration_since(session.created_at) >= self.ttl {
            map.remove(id);
            return false;
        }
        true
    }

    /// Remove a single session by ID.
    pub fn remove(&self, id: &str) -> bool {
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(id).is_some()
    }

    /// Invalidate every active web session (called on password set/clear).
    pub fn clear_all(&self) {
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        let map = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors_and_rhm_core() {
        assert_eq!(
            hex_encode(&sha256_digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256_digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256_digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            rhm_core::fs_tools::sha256_hex(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )
        );
    }

    #[test]
    fn hash_and_verify_password_round_trip() {
        let h1 = hash_password("correct-horse-battery-staple");
        let h2 = hash_password("correct-horse-battery-staple");

        // Format: v1:<32-hex-salt>:<64-hex-hash>
        assert!(is_valid_hash_format(&h1));
        assert_ne!(h1, h2, "each hash must use a unique random salt");

        assert!(verify_password_hash("correct-horse-battery-staple", &h1));
        assert!(verify_password_hash("correct-horse-battery-staple", &h2));
        assert!(!verify_password_hash("wrong-password", &h1));
        assert!(!verify_password_hash("", &h1));
        assert!(!verify_password_hash("abc", "v2:00:00"));
        assert!(!verify_password_hash("abc", "not-a-hash"));
    }

    #[test]
    fn password_store_persists_with_0600_and_honors_env_override() {
        let dir = std::env::temp_dir().join(format!("rhm-auth-2fa-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let hash_file = dir.join(".mcp_password_hash");

        let store = PasswordStore::load_with_env(Some(hash_file.clone()), None);
        assert!(!store.is_enabled());
        assert!(!store.verify("anything"));
        assert!(store.set_password("   ").is_err());

        store.set_password("my-secret-pass").expect("set password");
        assert!(store.is_enabled());
        assert!(store.verify("my-secret-pass"));
        assert!(!store.verify("wrong"));
        assert!(hash_file.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hash_file)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reloading from disk preserves password.
        let reloaded = PasswordStore::load_with_env(Some(hash_file.clone()), None);
        assert!(reloaded.is_enabled());
        assert!(reloaded.verify("my-secret-pass"));

        // Env override activates in memory without overwriting file on disk.
        let disk_before = std::fs::read_to_string(&hash_file).expect("read hash file");
        let with_env = PasswordStore::load_with_env(Some(hash_file.clone()), Some("env-override"));
        assert!(with_env.is_enabled());
        assert!(with_env.verify("env-override"));
        assert!(!with_env.verify("my-secret-pass"));
        let disk_after = std::fs::read_to_string(&hash_file).expect("read hash file after");
        assert_eq!(disk_before, disk_after);

        // Clearing removes file and disables 2FA.
        reloaded.clear_password().expect("clear password");
        assert!(!reloaded.is_enabled());
        assert!(!hash_file.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limiter_blocks_after_five_failures_and_resets_on_success() {
        let limiter = AuthRateLimiter::new();
        for _ in 0..4 {
            assert!(limiter.check("client-1").is_ok());
            assert!(limiter.record_failure("client-1").is_ok());
        }
        assert!(limiter.check("client-1").is_ok());
        // 5th failure triggers lockout.
        let retry = limiter
            .record_failure("client-1")
            .expect_err("5th failure locks out");
        assert!((1..=60).contains(&retry));
        assert!(limiter.check("client-1").is_err());

        // Independent key is unaffected.
        assert!(limiter.check("client-2").is_ok());

        // Success resets the key.
        limiter.record_success("client-1");
        assert!(limiter.check("client-1").is_ok());

        // Map size stays strictly bounded at MAX_RATE_LIMIT_KEYS under unique-key flood.
        for i in 0..(MAX_RATE_LIMIT_KEYS + 64) {
            let _ = limiter.record_failure(&format!("flood-{i}"));
        }
        let len = limiter
            .attempts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len();
        assert!(
            len <= MAX_RATE_LIMIT_KEYS,
            "rate limiter map grew beyond cap: {len} > {MAX_RATE_LIMIT_KEYS}"
        );
    }

    #[test]
    fn web_session_store_creates_validates_caps_and_clears() {
        let store = WebSessionStore::with_limits(3, Duration::from_secs(60));
        let s1 = store.create();
        assert_eq!(s1.len(), 64);
        assert!(store.validate(&s1));
        assert!(!store.validate("nonexistent"));

        let s2 = store.create();
        let s3 = store.create();
        assert_eq!(store.len(), 3);

        // Creating a 4th session evicts the oldest (s1).
        let s4 = store.create();
        assert_eq!(store.len(), 3);
        assert!(!store.validate(&s1));
        assert!(store.validate(&s2));
        assert!(store.validate(&s3));
        assert!(store.validate(&s4));

        // Individual remove.
        assert!(store.remove(&s2));
        assert!(!store.validate(&s2));

        // clear_all invalidates everything.
        store.clear_all();
        assert_eq!(store.len(), 0);
        assert!(!store.validate(&s3));
        assert!(!store.validate(&s4));
    }
}
