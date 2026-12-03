//! Optional 2FA password gate, rate limiting, and web dashboard session store.
//!
//! Uses a self-contained FIPS 180-4 SHA-256 implementation and OS-CSPRNG
//! `uuid::Uuid::new_v4()` so no extra Cargo dependencies are required.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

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

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, slot) in w.iter_mut().enumerate().take(16) {
        let j = i * 4;
        *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_IV;
    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        sha256_compress(&mut state, block);
    }

    let mut block = [0u8; 64];
    block[..rem.len()].copy_from_slice(rem);
    block[rem.len()] = 0x80;

    if rem.len() >= 56 {
        sha256_compress(&mut state, &block);
        block = [0u8; 64];
    }

    let bit_len = (data.len() as u64).wrapping_mul(8);
    block[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &block);

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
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
