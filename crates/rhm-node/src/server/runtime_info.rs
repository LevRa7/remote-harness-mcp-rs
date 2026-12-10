//! Persistence for `runtime.json` (bound port, drift, PID, and local MCP URL).
//!
//! Writes atomically with private (`0o600` on Unix) permissions into the node
//! config directory and never includes raw bearer tokens or password hashes.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(super) const RUNTIME_INFO_FILENAME: &str = "runtime.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct RuntimeInfo {
    pub requested_port: u16,
    pub bound_port: u16,
    pub port_drifted: bool,
    pub host: String,
    pub pid: u32,
    pub started_at_unix_ms: u64,
    pub mcp_url: String,
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(super) fn build_local_mcp_url(host: &str, bound_addr: SocketAddr) -> String {
    let trimmed = host.trim();
    let connect_host =
        if trimmed.is_empty() || trimmed == "0.0.0.0" || trimmed == "::" || trimmed == "[::]" {
            if bound_addr.ip().is_ipv6() && !bound_addr.ip().is_unspecified() {
                bound_addr.ip().to_string()
            } else {
                "127.0.0.1".to_string()
            }
        } else {
            trimmed
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string()
        };
    let port = bound_addr.port();
    if connect_host.contains(':') {
        format!("http://[{connect_host}]:{port}/mcp")
    } else {
        format!("http://{connect_host}:{port}/mcp")
    }
}

pub(super) fn default_runtime_info_path() -> PathBuf {
    if let Ok(explicit_dir) = std::env::var("RHM_CONFIG_DIR") {
        let trimmed = explicit_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(RUNTIME_INFO_FILENAME);
        }
    }
    rhm_core::policy::default_config_dir().join(RUNTIME_INFO_FILENAME)
}

/// Atomically write `data` to `path` with owner-only (`0o600` on Unix) file
/// permissions.
pub(super) fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .map(|v| v.to_string_lossy().to_string())
        .unwrap_or_else(|| RUNTIME_INFO_FILENAME.to_string());
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp_path)?;
    if let Err(err) = file.write_all(data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    }

    if let Err(first_err) = fs::rename(&temp_path, path) {
        // On Windows, `rename` can fail if the target exists concurrently; remove
        // and retry once before propagating the error.
        let _ = fs::remove_file(path);
        if fs::rename(&temp_path, path).is_err() {
            let _ = fs::remove_file(&temp_path);
            return Err(first_err);
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(())
}

pub(super) fn write_runtime_info_at(path: &Path, info: &RuntimeInfo) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(info)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    atomic_write_private(path, &bytes)
}

pub(super) fn remove_runtime_info_if_owned(
    path: &Path,
    expected_pid: u32,
    expected_port: u16,
    expected_started_at_unix_ms: u64,
) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let Ok(existing) = serde_json::from_str::<RuntimeInfo>(&raw) else {
        return;
    };
    if existing.pid != expected_pid
        || existing.bound_port != expected_port
        || existing.started_at_unix_ms != expected_started_at_unix_ms
    {
        return;
    }
    if let Err(err) = fs::remove_file(path) {
        if err.kind() != io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), %err, "failed to remove runtime.json on shutdown");
        }
    }
}

/// Removes `runtime.json` on graceful shutdown (or if startup aborts early)
/// provided the file still belongs to this node instance.
pub(super) struct RuntimeFileGuard {
    path: PathBuf,
    pid: u32,
    bound_port: u16,
    started_at_unix_ms: u64,
    cleaned: bool,
}

impl RuntimeFileGuard {
    pub(super) fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        remove_runtime_info_if_owned(
            &self.path,
            self.pid,
            self.bound_port,
            self.started_at_unix_ms,
        );
    }
}

impl Drop for RuntimeFileGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub(super) fn persist_runtime_info(info: &RuntimeInfo) -> Option<RuntimeFileGuard> {
    let path = default_runtime_info_path();
    match write_runtime_info_at(&path, info) {
        Ok(()) => Some(RuntimeFileGuard {
            path,
            pid: info.pid,
            bound_port: info.bound_port,
            started_at_unix_ms: info.started_at_unix_ms,
            cleaned: false,
        }),
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "failed to persist runtime.json; continuing without runtime discovery file"
            );
            None
        }
    }
}
