//! Local public shares (`share_file`, `serve_dir`, `share_list`, `unshare`)
//! and Google Drive transfer (`share_gdrive`).
//!
//! Local shares are backed by real loopback-only static HTTP servers. The slug
//! in the public URL is the credential, so it carries 64 bits of randomness and
//! every request is re-checked against the canonical share root.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

const SHARE_NAME_MAX: usize = 40;
const SHARE_SECRET_BYTES: usize = 8;
const DEFAULT_MAX_SHARES: usize = 32;
const DEFAULT_MAX_SHARE_BYTES: u64 = 32 * 1024 * 1024;
const MIN_MAX_SHARE_BYTES: u64 = 1024;
const MAX_MAX_SHARE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BATCH_CHUNKS: usize = 32;

const DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const DRIVE_FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const DRIVE_UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3/files";
const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const TRANSFER_FOLDER_NAME: &str = "_remote_harness_transfer";
const MAX_GDRIVE_OAUTH_POLL_THREADS: usize = 2;

static GDRIVE_OAUTH_POLL_GENERATION: AtomicU64 = AtomicU64::new(0);
static GDRIVE_OAUTH_POLL_ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct PollThreadGuard<'a>(&'a AtomicUsize);

impl Drop for PollThreadGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_poll_slot(active: &AtomicUsize, max: usize) -> Option<PollThreadGuard<'_>> {
    let mut current = active.load(Ordering::Acquire);
    loop {
        if current >= max {
            return None;
        }
        match active.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(PollThreadGuard(active)),
            Err(observed) => current = observed,
        }
    }
}

// Optional compile-time public OAuth token-exchange proxy URL (never an OAuth
// client secret). Public open-source releases must never embed Google OAuth
// client secrets in binaries. Users can configure either a stateless OAuth
// proxy via RHM_GDRIVE_OAUTH_PROXY_URL (or gdrive_client.json) or their own
// BYOK credentials via RHM_GDRIVE_CLIENT_ID / RHM_GDRIVE_CLIENT_SECRET or
// gdrive_client.json in the node's config directory.
const BUILTIN_GDRIVE_OAUTH_PROXY_URL: Option<&str> = option_env!("RHM_GDRIVE_OAUTH_PROXY_URL");

#[derive(Clone, Debug, PartialEq, Eq)]
enum GDriveAuthConfig {
    Direct {
        client_id: String,
        client_secret: String,
    },
    Proxy {
        base_url: String,
    },
}

impl GDriveAuthConfig {
    fn device_code_url(&self) -> String {
        match self {
            Self::Direct { .. } => DEVICE_CODE_URL.to_string(),
            Self::Proxy { base_url } => format!("{base_url}/device/code"),
        }
    }

    fn token_url(&self) -> String {
        match self {
            Self::Direct { .. } => TOKEN_URL.to_string(),
            Self::Proxy { base_url } => format!("{base_url}/token"),
        }
    }
}

fn normalize_oauth_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("RHM_GDRIVE_OAUTH_PROXY_URL must not be empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_https = lower.starts_with("https://");
    let is_loopback_http = lower.starts_with("http://127.0.0.1:")
        || lower == "http://127.0.0.1"
        || lower.starts_with("http://localhost:")
        || lower == "http://localhost"
        || lower.starts_with("http://[::1]:")
        || lower == "http://[::1]";
    if !is_https && !is_loopback_http {
        return Err(
            "RHM_GDRIVE_OAUTH_PROXY_URL must use https:// (or http://127.0.0.1 / http://localhost for local testing)"
                .to_string(),
        );
    }
    Ok(trimmed.to_string())
}

pub static SHARE_REGISTRY: OnceLock<Mutex<ShareRegistry>> = OnceLock::new();
static PUBLIC_BASE_URL: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn public_base_slot() -> &'static Mutex<Option<String>> {
    PUBLIC_BASE_URL.get_or_init(|| Mutex::new(None))
}

/// Set (or clear) the active public tunnel base URL (Tailscale Funnel or
/// Cloudflare Quick Tunnel) used to construct share links.
pub fn set_public_base_url(url: Option<String>) {
    let normalized = url
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty());
    let mut slot = public_base_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = normalized;
}

/// Outcome of resolving an HTTP `GET`/`HEAD` request against `/share/{slug}`
/// on the main node server.
pub enum ShareHttpResponse {
    File {
        path: PathBuf,
        content_type: &'static str,
    },
    Html(String),
    Redirect(String),
    NotFound,
    PayloadTooLarge,
}

/// Resolve an incoming public share request (`/share/{slug}` or
/// `/share/{slug}/{*rest}`) against the active [`SHARE_REGISTRY`].
pub fn resolve_share_http(slug: &str, sub_path: &str, raw_request_path: &str) -> ShareHttpResponse {
    let root = {
        let registry = lock_registry();
        registry.shares.get(slug).map(|entry| entry.root.clone())
    };
    let Some(root) = root else {
        return ShareHttpResponse::NotFound;
    };
    let Some(path) = resolve_share_path(&root, sub_path) else {
        return ShareHttpResponse::NotFound;
    };
    let Ok(metadata) = fs::metadata(&path) else {
        return ShareHttpResponse::NotFound;
    };

    if metadata.is_dir() {
        if !raw_request_path.ends_with('/') {
            return ShareHttpResponse::Redirect(format!("{raw_request_path}/"));
        }
        let index = resolve_share_index(&path);
        if let Some(index) = index {
            let Ok(index_meta) = fs::metadata(&index) else {
                return ShareHttpResponse::NotFound;
            };
            if index_meta.len() > max_share_bytes() {
                return ShareHttpResponse::PayloadTooLarge;
            }
            return ShareHttpResponse::File {
                content_type: content_type_for(&index),
                path: index,
            };
        }
        return match render_directory_listing_html(&path, sub_path) {
            Ok(html) => ShareHttpResponse::Html(html),
            Err(_) => ShareHttpResponse::NotFound,
        };
    }

    if metadata.is_file() {
        if metadata.len() > max_share_bytes() {
            return ShareHttpResponse::PayloadTooLarge;
        }
        return ShareHttpResponse::File {
            content_type: content_type_for(&path),
            path,
        };
    }

    ShareHttpResponse::NotFound
}

/// In-memory registry of active local shares. The registry itself is guarded by
/// a process-wide [`Mutex`] (see [`share_registry`]).
#[derive(Default)]
pub struct ShareRegistry {
    pub shares: BTreeMap<String, ShareEntry>,
}

impl ShareRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.shares.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shares.is_empty()
    }

    pub fn contains(&self, name_or_slug: &str) -> bool {
        self.shares.contains_key(name_or_slug)
            || self
                .shares
                .values()
                .any(|share| share.name.eq_ignore_ascii_case(name_or_slug))
    }
}

/// One published file or directory.
pub struct ShareEntry {
    pub kind: String,
    pub name: String,
    pub slug: String,
    pub root: PathBuf,
    pub source: PathBuf,
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub created_at: String,
    pub port: u16,
    owned_copy: bool,
    server: Option<ShareServer>,
}

struct ShareServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

/// Return the process-wide share registry, creating it on first use.
pub fn share_registry() -> &'static Mutex<ShareRegistry> {
    SHARE_REGISTRY.get_or_init(|| Mutex::new(ShareRegistry::default()))
}

fn lock_registry() -> MutexGuard<'static, ShareRegistry> {
    share_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Stop every local share server. Primarily useful for tests and shutdown.
pub fn stop_all_shares() -> usize {
    let mut registry = lock_registry();
    let entries: Vec<ShareEntry> = std::mem::take(&mut registry.shares).into_values().collect();
    for entry in &entries {
        let Some(server) = &entry.server else {
            continue;
        };
        server.stop.store(true, Ordering::Release);
    }
    let mut stopped = 0;
    for entry in entries {
        if stop_server(entry.server) {
            stopped += 1;
        }
        if entry.owned_copy {
            let _ = remove_owned_copy(&entry.root);
        }
    }
    stopped
}

/// Alias for [`stop_all_shares`].
pub fn stop_all() -> usize {
    stop_all_shares()
}

/// Tool schemas for the four local-share tools plus Google Drive transfer.
pub fn share_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "share_file",
            description: "Publish one local file to a public HTTPS URL.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" },
                    "overwrite": { "type": "boolean" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "serve_dir",
            description: "Serve a local directory read-only over a public HTTPS URL.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "name": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "share_list",
            description: "List active public shares.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "unshare",
            description: "Stop a public share and revoke its URL.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "share_gdrive",
            description:
                "Upload files to Google Drive (OAuth Device Flow, drive.file scope) using \
                          a REQUIRED per-account token (account='<email>'), share explicit Drive \
                          links, delete temporary transfers, clean up old transfers, or log out. \
                          Account workflow: ALWAYS pass account='<email>' (first look up your own \
                          Google email via profile:get_self_profile in Gemini or another \
                          Google-authenticated client, or ask the user) so each Google account \
                          uses its own isolated token file (gdrive_token_<email>.json) and uploads \
                          directly to that account's Drive; if that account has no token yet, \
                          share_gdrive returns status='auth_required' so the user can authorize it \
                          once. Calls without account are rejected (never fall back to a shared \
                          token). If you have no Google account (non-Google MCP client) and the \
                          user did not specifically ask for Google Drive, use share_file or \
                          serve_dir instead. Use action='share' with anyone_with_link=true when \
                          the user explicitly requests a shareable Google Drive link.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["upload", "share", "delete", "cleanup", "logout"]
                    },
                    "path": { "type": "string" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "glob_pattern": { "type": "string" },
                    "chunks": { "type": "integer" },
                    "pack_zip": { "type": "boolean" },
                    "archive_name": { "type": "string" },
                    "folder_name": { "type": "string" },
                    "keep": { "type": "boolean" },
                    "file_id": { "type": "string" },
                    "file_ids": {
                        "type": "array",
                        "items": { "type": "string" }
                    },
                    "account": {
                        "type": "string",
                        "description": "REQUIRED. Google account email selecting an isolated per-account OAuth token (gdrive_token_<email>.json). Always pass the active Google account email; never omit."
                    },
                    "share_with_email": {
                        "type": "string",
                        "description": "Google account email to grant reader access (no notification email) on the transfer folder (and file_id if provided)."
                    },
                    "anyone_with_link": {
                        "type": "boolean",
                        "description": "If true, grant anyone-with-the-link reader access on uploaded file(s) or specified file_id(s) and return direct_download_url."
                    },
                    "max_age_hours": { "type": "number" }
                },
                "required": ["account"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// Local shares
// ---------------------------------------------------------------------------

/// Publish a copy of `path`. The published bytes never change when the source
/// file changes, and `unshare` deletes only the copy this module created.
pub fn share_file(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_mutable(policy, "publishing files")?;

    let raw = required_string(args, "path")?;
    let source = resolve_existing_path(policy, raw).map_err(|error| {
        // SEC-05: surface sensitive-path refusals instead of masking them.
        if error.contains("sensitive path") {
            error
        } else {
            format!("file not found: {raw}: {error}")
        }
    })?;
    let metadata =
        fs::metadata(&source).map_err(|error| format!("file not found: {raw}: {error}"))?;
    if metadata.is_dir() {
        return Err(format!(
            "not a file: {raw} (use serve_dir to publish a directory)"
        ));
    }
    if !metadata.is_file() {
        return Err(format!("not a regular file: {raw}"));
    }

    let size = metadata.len();
    let limit = max_share_bytes();
    if size > limit {
        return Err(format!(
            "file is {size} bytes; the public share limit is {limit} bytes \
             (raise MESH_WEB_MAX_BYTES if this is intentional)"
        ));
    }

    if is_protected_source(&source, false) {
        return Err("refusing to publish the node's configuration or credentials".to_string());
    }
    if overlaps_share_storage(&source, false) {
        return Err("refusing to publish the share storage directory".to_string());
    }

    let fallback = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let display = clean_share_name(
        args.get("name")
            .and_then(Value::as_str)
            .unwrap_or(&fallback),
        "file",
    );
    let overwrite = truthy(args.get("overwrite"));
    let filename = source
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());

    let mut registry = lock_registry();
    if let Some(existing) = find_slug_by_name(&registry, &display) {
        if !overwrite {
            return Err(format!(
                "share name '{display}' already exists (slug {existing}); \
                 pass overwrite=true to replace it or choose another name"
            ));
        }
        if let Some(entry) = registry.shares.remove(&existing) {
            let _ = remove_entry(entry);
        }
    }
    if registry.shares.len() >= max_shares() {
        return Err(format!(
            "share limit reached ({}); call unshare for a share you no longer need",
            max_shares()
        ));
    }

    let slug = unique_slug(&registry, &display);
    let root = public_root().join(&slug);
    fs::create_dir_all(&root)
        .map_err(|error| format!("could not create the share root: {error}"))?;
    let destination = root.join(&filename);
    if let Err(error) = fs::copy(&source, &destination) {
        let _ = fs::remove_dir_all(&root);
        return Err(format!(
            "could not copy the file into the share root: {error}"
        ));
    }

    let server = match start_share_server(root.clone(), slug.clone()) {
        Ok(server) => server,
        Err(error) => {
            let _ = fs::remove_dir_all(&root);
            return Err(error);
        }
    };
    let port = server.port;
    registry.shares.insert(
        slug.clone(),
        ShareEntry {
            kind: "file".to_string(),
            name: display.clone(),
            slug: slug.clone(),
            root,
            source,
            filename: Some(filename.clone()),
            size: Some(size),
            created_at: now_iso(),
            port,
            owned_copy: true,
            server: Some(server),
        },
    );

    let suffix = format!("/{}", percent_encode(&filename));
    Ok(json!({
        "ok": true,
        "url": public_link(&slug, &suffix, port),
        "slug": slug,
        "name": display,
        "kind": "file",
        "file": display_path(&destination),
        "size": size,
        "local_url": format!("http://127.0.0.1:{port}{suffix}"),
        "note": "The URL is the credential: anyone who has it can read this file. \
                 Call unshare to revoke it."
    }))
}

/// Serve a directory in place from the node.
pub fn serve_dir(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_mutable(policy, "publishing directories")?;

    let raw = required_string(args, "path")?;
    let root = resolve_existing_path(policy, raw).map_err(|error| {
        // SEC-05: surface sensitive-path refusals instead of masking them.
        if error.contains("sensitive path") {
            error
        } else {
            format!("not a directory: {raw}: {error}")
        }
    })?;
    let metadata =
        fs::metadata(&root).map_err(|error| format!("not a directory: {raw}: {error}"))?;
    if !metadata.is_dir() {
        return Err(format!("not a directory: {raw}"));
    }
    if is_protected_source(&root, true) {
        return Err("refusing to publish the node's configuration or credentials".to_string());
    }
    if overlaps_share_storage(&root, true) {
        return Err(format!(
            "refusing to publish '{}': it overlaps the share storage directory",
            root.display()
        ));
    }

    let fallback = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "dir".to_string());
    let display = clean_share_name(
        args.get("name")
            .and_then(Value::as_str)
            .unwrap_or(&fallback),
        "dir",
    );

    let mut registry = lock_registry();
    if let Some(existing) = find_slug_by_name(&registry, &display) {
        return Err(format!(
            "share name '{display}' already exists (slug {existing}); \
             call unshare first or pass another name"
        ));
    }
    if registry.shares.len() >= max_shares() {
        return Err(format!(
            "share limit reached ({}); call unshare for a share you no longer need",
            max_shares()
        ));
    }

    let slug = unique_slug(&registry, &display);
    let server = start_share_server(root.clone(), slug.clone())?;
    let port = server.port;
    registry.shares.insert(
        slug.clone(),
        ShareEntry {
            kind: "dir".to_string(),
            name: display.clone(),
            slug: slug.clone(),
            root: root.clone(),
            source: root.clone(),
            filename: None,
            size: None,
            created_at: now_iso(),
            port,
            owned_copy: false,
            server: Some(server),
        },
    );

    Ok(json!({
        "ok": true,
        "url": public_link(&slug, "/", port),
        "slug": slug,
        "name": display,
        "kind": "dir",
        "root": display_path(&root),
        "local_url": format!("http://127.0.0.1:{port}/"),
        "note": "Served in place from the node (no copy). The URL is the credential; \
                 call unshare to stop the server."
    }))
}

/// List active shares with their public and loopback URLs.
pub fn share_list() -> Result<Value, String> {
    let registry = lock_registry();
    let mut rows: Vec<(String, Value)> = Vec::with_capacity(registry.shares.len());
    for entry in registry.shares.values() {
        let suffix = if entry.kind == "file" {
            entry
                .filename
                .as_deref()
                .map(|filename| format!("/{}", percent_encode(filename)))
                .unwrap_or_else(|| "/".to_string())
        } else {
            "/".to_string()
        };
        let running = server_running(&entry.server);
        let local_url = if running {
            Value::String(format!("http://127.0.0.1:{}{}", entry.port, suffix))
        } else {
            Value::Null
        };
        rows.push((
            entry.created_at.clone(),
            json!({
                "name": entry.name,
                "slug": entry.slug,
                "kind": entry.kind,
                "url": public_link(&entry.slug, &suffix, entry.port),
                "local_url": local_url,
                "root": display_path(&entry.root),
                "source": display_path(&entry.source),
                "size_bytes": entry.size,
                "created_at": entry.created_at,
                "running": running
            }),
        ));
    }
    rows.sort_by_key(|row| row.0.clone());
    let shares: Vec<Value> = rows.into_iter().map(|(_, value)| value).collect();
    let count = shares.len();
    Ok(json!({
        "shares": shares,
        "count": count,
        "public_base": configured_public_base().unwrap_or_else(|| "http://127.0.0.1".to_string()),
        "user": std::env::var("MESH_USER")
            .ok()
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "local".to_string())
    }))
}

/// Arguments accepted by [`unshare`]: either a tool-argument object or a bare
/// share name/slug/URL.
pub trait UnshareTarget {
    fn into_unshare_args(self) -> Value;
}

impl UnshareTarget for Value {
    fn into_unshare_args(self) -> Value {
        self
    }
}

impl UnshareTarget for &Value {
    fn into_unshare_args(self) -> Value {
        self.clone()
    }
}

impl UnshareTarget for String {
    fn into_unshare_args(self) -> Value {
        json!({ "name": self })
    }
}

impl UnshareTarget for &String {
    fn into_unshare_args(self) -> Value {
        json!({ "name": self })
    }
}

impl UnshareTarget for &str {
    fn into_unshare_args(self) -> Value {
        json!({ "name": self })
    }
}

/// Revoke a share by name, slug, or public URL. Accepts either a tool-argument
/// object (`{"name": ...}`) or a bare target string.
pub fn unshare<T: UnshareTarget>(policy: &NodePolicy, target: T) -> Result<Value, String> {
    ensure_mutable(policy, "revoking shares")?;

    let args = target.into_unshare_args();
    let target = args
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| args.get("slug").and_then(Value::as_str))
        .or_else(|| args.get("url").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "name is required".to_string())?;

    let mut registry = lock_registry();
    let slug = resolve_slug(&registry, target).ok_or_else(|| {
        format!("no share named '{target}' (call share_list to see active shares)")
    })?;
    let entry = registry
        .shares
        .remove(&slug)
        .ok_or_else(|| format!("no share named '{target}'"))?;
    let name = entry.name;
    let server_stopped = stop_server(entry.server);
    let files_removed = if entry.owned_copy {
        remove_owned_copy(&entry.root).is_ok()
    } else {
        false
    };

    Ok(json!({
        "ok": true,
        "slug": slug,
        "name": name,
        "server_stopped": server_stopped,
        "files_removed": files_removed
    }))
}

fn ensure_mutable(policy: &NodePolicy, action: &str) -> Result<(), String> {
    if policy.read_only {
        Err(format!(
            "server is in read-only mode: {action} is disabled on this node"
        ))
    } else {
        Ok(())
    }
}

fn find_slug_by_name(registry: &ShareRegistry, name: &str) -> Option<String> {
    registry
        .shares
        .values()
        .find(|share| share.name == name)
        .map(|share| share.slug.clone())
}

fn resolve_slug(registry: &ShareRegistry, target: &str) -> Option<String> {
    let key = target.trim();
    if registry.shares.contains_key(key) {
        return Some(key.to_string());
    }

    let folded = key.to_lowercase();
    let by_name: Vec<String> = registry
        .shares
        .values()
        .filter(|share| share.name == folded)
        .map(|share| share.slug.clone())
        .collect();
    match by_name.as_slice() {
        [only] => return Some(only.clone()),
        [_, _, ..] => return None,
        _ => {}
    }

    let without_scheme = key.split_once("://").map(|(_, rest)| rest).unwrap_or(key);
    let path = without_scheme
        .split(['?', '#'])
        .next()
        .unwrap_or(without_scheme);
    for segment in path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .take(3)
    {
        if registry.shares.contains_key(segment) {
            return Some(segment.to_string());
        }
    }
    None
}

fn server_running(server: &Option<ShareServer>) -> bool {
    server.as_ref().is_some_and(|server| {
        !server.stop.load(Ordering::Acquire)
            && server
                .handle
                .as_ref()
                .is_none_or(|handle| !handle.is_finished())
    })
}

fn stop_server(server: Option<ShareServer>) -> bool {
    let Some(server) = server else {
        return false;
    };
    server.stop.store(true, Ordering::Release);
    // The accept loop is blocked inside `accept()` (zero CPU while idle), so
    // wake it with a loopback probe connection instead of relying on the next
    // real client request. A refused/failed probe means the listener is
    // already gone and the thread is about to exit.
    let probe = SocketAddr::from(([127, 0, 0, 1], server.port));
    let _ = TcpStream::connect_timeout(&probe, Duration::from_millis(500));
    if let Some(handle) = server.handle {
        let _ = handle.join();
    }
    true
}

fn remove_entry(entry: ShareEntry) -> bool {
    let stopped = stop_server(entry.server);
    if entry.owned_copy {
        let _ = remove_owned_copy(&entry.root);
    }
    stopped
}

fn remove_owned_copy(root: &Path) -> io::Result<()> {
    let public = public_root();
    let canonical_public = fs::canonicalize(&public);
    let public = canonical_public.unwrap_or(public);
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if root == public || !path_is_within(&public, &root) {
        return Ok(());
    }
    match fs::remove_dir_all(&root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn start_share_server(root: PathBuf, slug: String) -> Result<ShareServer, String> {
    // The listener stays BLOCKING: `accept()` parks in the kernel until a
    // client connects or the shutdown probe wakes it, so an idle share server
    // uses no CPU (no busy-polling).
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| format!("could not bind the local share server: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("could not read the local share port: {error}"))?
        .port();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = thread::Builder::new()
        .name(format!("rhm-share-{port}"))
        .spawn(move || run_share_server(listener, root, slug, thread_stop))
        .map_err(|error| format!("could not start the local share server: {error}"))?;
    Ok(ShareServer {
        port,
        stop,
        handle: Some(handle),
    })
}

fn run_share_server(listener: TcpListener, root: PathBuf, slug: String, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        let Ok((stream, _)) = listener.accept() else {
            break;
        };
        // The shutdown probe arrives only after the stop flag is set; a real
        // client racing with shutdown is simply dropped.
        if stop.load(Ordering::Acquire) {
            break;
        }
        // Some platforms let an accepted socket inherit the listener's
        // non-blocking mode; make each request connection blocking.
        let _ = stream.set_nonblocking(false);
        let root = root.clone();
        let slug = slug.clone();
        let _ = thread::Builder::new()
            .name("rhm-share-request".to_string())
            .spawn(move || {
                let _ = handle_share_client(stream, &root, &slug);
            });
    }
}

fn handle_share_client(mut stream: TcpStream, root: &Path, slug: &str) -> io::Result<()> {
    let result = handle_share_client_inner(&mut stream, root, slug);
    let _ = stream.shutdown(std::net::Shutdown::Write);
    result
}

fn handle_share_client_inner(stream: &mut TcpStream, root: &Path, slug: &str) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    if request_line.len() > 16 * 1024 {
        return write_plain(stream, 414, "URI Too Long", b"uri too long\n", false);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !target.starts_with('/') {
        return write_plain(stream, 400, "Bad Request", b"bad request\n", false);
    }

    let mut header = String::new();
    loop {
        header.clear();
        let read = reader.read_line(&mut header)?;
        if read == 0 || header == "\r\n" || header == "\n" || header.len() > 16 * 1024 {
            break;
        }
    }

    let head = method == "HEAD";
    if method != "GET" && !head {
        return write_method_not_allowed(stream);
    }

    let raw_path = target.split('?').next().unwrap_or("/");
    // Public links carry the credential slug; loopback links do not. Accept
    // both so the returned `url` and `local_url` are equally usable.
    let slug_prefix = format!("/{slug}");
    let route_path = if raw_path == slug_prefix.as_str() {
        "/"
    } else if let Some(rest) = raw_path.strip_prefix(slug_prefix.as_str()) {
        if rest.starts_with('/') {
            rest
        } else {
            raw_path
        }
    } else {
        raw_path
    };
    let Some(path) = resolve_share_path(root, route_path) else {
        return write_plain(stream, 404, "Not Found", b"not found\n", head);
    };
    let Ok(metadata) = fs::metadata(&path) else {
        return write_plain(stream, 404, "Not Found", b"not found\n", head);
    };

    if metadata.is_dir() {
        if !raw_path.ends_with('/') {
            return write_redirect(stream, &format!("{raw_path}/"));
        }
        let Some(index) = resolve_share_index(&path) else {
            return serve_directory_listing(stream, &path, route_path, head);
        };
        return serve_file(stream, &index, head);
    }
    if metadata.is_file() {
        return serve_file(stream, &path, head);
    }
    write_plain(stream, 404, "Not Found", b"not found\n", head)
}

fn write_plain(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
    head: bool,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    if !head {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn write_method_not_allowed(stream: &mut TcpStream) -> io::Result<()> {
    const BODY: &[u8] = b"method not allowed\n";
    write!(
        stream,
        "HTTP/1.1 405 Method Not Allowed\r\n\
         Allow: GET, HEAD\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        BODY.len()
    )?;
    stream.write_all(BODY)?;
    stream.flush()
}

fn sanitize_redirect_location(location: &str) -> String {
    let cleaned: String = location.chars().filter(|c| !c.is_control()).collect();
    if cleaned.starts_with("//") || cleaned.starts_with("/\\") || !cleaned.starts_with('/') {
        "/".to_string()
    } else {
        cleaned
    }
}

fn write_redirect(stream: &mut TcpStream, location: &str) -> io::Result<()> {
    let safe_location = sanitize_redirect_location(location);
    write!(
        stream,
        "HTTP/1.1 301 Moved Permanently\r\n\
         Location: {safe_location}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n"
    )?;
    stream.flush()
}

/// Content types a browser could treat as active content when rendered from
/// the share server's origin. Shared files of these types are forced to
/// download so untrusted bytes can never execute in (or XSS) the origin that
/// served them.
fn share_content_type_is_active(content_type: &str) -> bool {
    let lower = content_type.to_ascii_lowercase();
    lower.starts_with("text/html")
        || lower.starts_with("image/svg+xml")
        || lower.starts_with("application/xhtml+xml")
        || lower.starts_with("application/javascript")
        || lower.starts_with("text/javascript")
}

/// Serve a shared file over the standalone TCP share server. Every byte is
/// unauthenticated public content, so responses always carry
/// `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`,
/// and active content types additionally get
/// `Content-Disposition: attachment` (SEC-03).
fn serve_file(stream: &mut TcpStream, path: &Path, head: bool) -> io::Result<()> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length > max_share_bytes() {
        return write_plain(
            stream,
            413,
            "Payload Too Large",
            b"file exceeds the share response limit\n",
            head,
        );
    }
    let content_type = content_type_for(path);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: sandbox\r\n\
         Content-Type: {content_type}\r\n"
    )?;
    if share_content_type_is_active(content_type) {
        write!(stream, "Content-Disposition: attachment\r\n")?;
    }
    write!(
        stream,
        "Content-Length: {length}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    )?;
    if !head {
        io::copy(&mut file, stream)?;
    }
    stream.flush()
}

fn render_directory_listing_html(dir: &Path, request_path: &str) -> io::Result<String> {
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        // SEC-05: hide sensitive credential/node-state entries and protected
        // source files (`.env`, `*.db`, `*.token`, ...); fetching them would
        // 404 through `resolve_share_path` anyway.
        let path = entry.path();
        if crate::policy::is_sensitive_read_path(&path) || is_protected_source(&path, is_dir) {
            continue;
        }
        entries.push((name, is_dir));
    }
    entries.sort_by_cached_key(|entry| entry.0.to_lowercase());

    let title = escape_html(request_path);
    let mut html = String::from(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>Index of ",
    );
    html.push_str(&title);
    html.push_str("</title></head><body><h1>Index of ");
    html.push_str(&title);
    html.push_str("</h1><ul>");
    for (name, is_dir) in entries {
        let suffix = if is_dir { "/" } else { "" };
        html.push_str("<li><a href=\"");
        html.push_str(&percent_encode(&name));
        html.push_str(suffix);
        html.push_str("\">");
        html.push_str(&escape_html(&name));
        html.push_str(suffix);
        html.push_str("</a></li>");
    }
    html.push_str("</ul></body></html>");
    Ok(html)
}

fn serve_directory_listing(
    stream: &mut TcpStream,
    dir: &Path,
    request_path: &str,
    head: bool,
) -> io::Result<()> {
    let body = render_directory_listing_html(dir, request_path)?.into_bytes();
    // The listing is server-rendered with escaped entry names; isolate it
    // from the origin (`nosniff` + CSP `sandbox`) while keeping it viewable.
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: sandbox\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    if !head {
        stream.write_all(&body)?;
    }
    stream.flush()
}

fn content_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// Resolve a shared directory's `index.html`, refusing anything that escapes the
/// directory or points at a sensitive credential/node-state target (SEC-05).
fn resolve_share_index(dir: &Path) -> Option<PathBuf> {
    let canonical_dir = fs::canonicalize(dir).ok()?;
    let index = fs::canonicalize(canonical_dir.join("index.html")).ok()?;
    if !index.is_file() || !path_is_within(&canonical_dir, &index) {
        return None;
    }
    if crate::policy::is_sensitive_read_path(&index) || is_protected_source(&index, false) {
        return None;
    }
    Some(index)
}

/// Resolve a request path under a canonical share root. Any `..` segment, NUL,
/// drive prefix, symlink that leaves the root, or sensitive credential/config
/// target (SEC-05) is rejected.
pub fn resolve_share_path(root: &Path, request_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(request_path)?;
    if decoded.contains('\0') {
        return None;
    }
    let normalized = decoded.replace('\\', "/");
    let canonical_root = fs::canonicalize(root).ok()?;
    let mut candidate = canonical_root.clone();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains(':') {
            return None;
        }
        candidate.push(segment);
    }
    let canonical = fs::canonicalize(candidate).ok()?;
    if !path_is_within(&canonical_root, &canonical) {
        return None;
    }
    // SEC-05: a published share must never serve sensitive credential or
    // node-state files, even when they live inside the shared root. This is
    // the same guard as `NodePolicy::check_read`, plus the protected-source
    // guard used when publishing, so `.env`/`*.db`/`*.token` files inside a
    // `serve_dir` root can never be served either.
    if crate::policy::is_sensitive_read_path(&canonical) || is_protected_source(&canonical, false) {
        return None;
    }
    Some(canonical)
}

/// Alias for [`resolve_share_path`] for callers that only need the join guard.
pub fn safe_join(root: &Path, request_path: &str) -> Option<PathBuf> {
    resolve_share_path(root, request_path)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let allowed = byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~');
        if allowed {
            encoded.push(*byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn path_is_within(root: &Path, candidate: &Path) -> bool {
    let root: Vec<String> = root.components().map(component_key).collect();
    let candidate: Vec<String> = candidate.components().map(component_key).collect();
    candidate.len() >= root.len() && candidate[..root.len()] == root[..]
}

fn component_key(component: Component<'_>) -> String {
    let raw = component.as_os_str().to_string_lossy().to_string();
    if cfg!(windows) {
        let normalized = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            raw
        };
        normalized.to_lowercase()
    } else {
        raw
    }
}

/// Return the active public base URL from the runtime tunnel URL set via
/// [`set_public_base_url`] (Tailscale Funnel or Cloudflare Quick Tunnel),
/// falling back to `MESH_PUBLIC_URL` when no embedded tunnel is active.
pub fn configured_public_base() -> Option<String> {
    if let Some(runtime_url) = public_base_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return Some(runtime_url);
    }
    std::env::var("MESH_PUBLIC_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}

fn public_link(slug: &str, suffix: &str, port: u16) -> String {
    match configured_public_base() {
        Some(base) => format!("{base}/share/{slug}{suffix}"),
        None => format!("http://127.0.0.1:{port}/{slug}{suffix}"),
    }
}

/// User-facing path text: Windows canonicalization adds a `\\?\` verbatim
/// prefix, which is noise in tool results (and not what the Python reference
/// reports).
fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    text.into_owned()
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{key} is required"))
}

fn resolve_existing_path(policy: &NodePolicy, raw: &str) -> Result<PathBuf, String> {
    let expanded = expand_user_path(raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        policy.resolve_path(raw)
    };
    // SEC-05: never resolve (or later publish) sensitive credential/config
    // targets, even when they do not exist on disk yet. The refusal is
    // categorical and runs before the sandbox check so it cannot depend on
    // transient sandbox state.
    policy.check_read(&candidate)?;
    policy.check_sandbox_path(&candidate)?;
    let canonical =
        fs::canonicalize(&candidate).map_err(|error| format!("path not found: {raw}: {error}"))?;
    // A symlink can hide a sensitive target; re-check the resolved location.
    policy.check_read(&canonical)?;
    Ok(canonical)
}

fn expand_user_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn clean_share_name(value: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(value.len());
    for character in value.trim().to_lowercase().chars() {
        if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
            cleaned.push(character);
        } else {
            cleaned.push('-');
        }
    }
    while cleaned.contains("--") {
        cleaned = cleaned.replace("--", "-");
    }
    let cleaned = cleaned.trim_matches(['-', '_']).to_string();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.chars().take(SHARE_NAME_MAX).collect()
    }
}

fn unique_slug(registry: &ShareRegistry, name: &str) -> String {
    loop {
        let slug = format!("{name}-{}", random_hex(SHARE_SECRET_BYTES));
        if !registry.shares.contains_key(&slug) {
            return slug;
        }
    }
}

fn random_hex(bytes: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes * 2);
    while output.len() < bytes * 2 {
        // Derive uniform CSPRNG bytes from OS-backed UUID v4 entropy via SHA-256.
        let mut raw = [0u8; 32];
        raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        raw[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
        let digest = Sha256::digest(raw);
        for byte in digest {
            if output.len() >= bytes * 2 {
                break;
            }
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    output
}

fn max_shares() -> usize {
    std::env::var("MESH_WEB_MAX_SHARES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_SHARES)
        .max(1)
}

fn max_share_bytes() -> u64 {
    std::env::var("MESH_WEB_MAX_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_SHARE_BYTES)
        .clamp(MIN_MAX_SHARE_BYTES, MAX_MAX_SHARE_BYTES)
}

fn web_dir() -> PathBuf {
    std::env::var("MESH_WEB_DIR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("remote-harness-mcp-web"))
}

fn public_root() -> PathBuf {
    web_dir().join("public")
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        _ => false,
    }
}

fn is_protected_source(path: &Path, directory: bool) -> bool {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let config = protected_config_dir();
    if is_inside_protected_config(&canonical) {
        return true;
    }
    if directory && path_is_within(&canonical, &config) {
        return true;
    }
    let name = canonical
        .file_name()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        name.as_str(),
        "agent.env"
            | "domain.env"
            | "registry.json"
            | "web.token"
            | "control.token"
            | "onboarding.pending.json"
            | "gdrive_token.json"
            | "gdrive_client.json"
            | "gui_agent.json"
    ) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".env")
        || lower == ".mcp_token"
        || (lower.starts_with("gdrive_token_") && lower.ends_with(".json"))
        || lower.ends_with(".db")
        || lower.ends_with(".db-wal")
        || lower.ends_with(".db-shm")
        || lower.ends_with(".db-journal")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite-shm")
        || lower.ends_with(".token")
}

fn is_inside_protected_config(path: &Path) -> bool {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    path_is_within(&protected_config_dir(), &canonical)
}

fn protected_config_dir() -> PathBuf {
    let config = gdrive_config_dir();
    let canonical = fs::canonicalize(&config);
    canonical.unwrap_or(config)
}

fn overlaps_share_storage(path: &Path, directory: bool) -> bool {
    let storage = public_root();
    let canonical_storage = fs::canonicalize(&storage);
    let storage = canonical_storage.unwrap_or(storage);
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if path_is_within(&storage, &path) {
        return true;
    }
    directory && path_is_within(&path, &storage)
}

fn now_iso() -> String {
    format_rfc3339_utc(SystemTime::now())
}

fn format_rfc3339_utc(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let adjusted = if z >= 0 { z } else { z - 146_096 };
    let era = adjusted / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month_prime = (5 * doy + 2) / 153;
    let day = doy - ((153 * month_prime + 2) / 5) + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

// ---------------------------------------------------------------------------
// Google Drive transfer
// ---------------------------------------------------------------------------

enum AuthState {
    Authorized(String),
    Required(Value),
}

/// Upload to Google Drive, delete temporary transfers, clean up old transfers,
/// or revoke the local token.
///
/// The v0.7.6 short-circuit is deliberate: `cleanup` and `logout` with no local
/// token file return `status = "not_authenticated"` immediately and never start
/// a Device Flow.
pub fn share_gdrive(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    if policy.read_only {
        return Err(
            "server is in read-only mode: uploading files to Google Drive is disabled on this node"
                .to_string(),
        );
    }

    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "upload".to_string());
    let account = match args
        .get("account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => validate_gdrive_email(raw)?,
        None => {
            return Err(
                "missing required parameter 'account' (Google account email). \
                 Look up your active Google account email (e.g. via profile:get_self_profile, \
                 or ask the user which Google Drive account to use) and retry share_gdrive with \
                 account='<email>'. Each Google account uses its own isolated OAuth token and \
                 will prompt for authorization if not yet linked."
                    .to_string(),
            );
        }
    };

    match action.as_str() {
        "cleanup" | "logout" => {
            if !gdrive_token_path_for(Some(account.as_str())).is_file() {
                return Ok(json!({
                    "ok": true,
                    "status": "not_authenticated",
                    "action": action.clone(),
                    "account": account,
                    "cleaned": 0,
                    "deleted_count": 0,
                    "revoked_remotely": false,
                    "token_deleted": false,
                    "note": "not_authenticated"
                }));
            }
            if action == "logout" {
                return gdrive_logout(Some(account.as_str()));
            }
            let max_age_hours = args
                .get("max_age_hours")
                .and_then(Value::as_f64)
                .unwrap_or(24.0);
            let folder_name = args
                .get("folder_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(TRANSFER_FOLDER_NAME);
            cleanup_gdrive_transfers(max_age_hours, folder_name, Some(account.as_str()))
        }
        "share" => share_gdrive_access(args, Some(account.as_str())),
        "delete" => {
            let file_id = args
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let file_ids = string_array(args.get("file_ids"))?;
            delete_gdrive_files(file_id.as_deref(), &file_ids, Some(account.as_str()))
        }
        "upload" => upload_gdrive(policy, args, Some(account.as_str())),
        other => Err(format!(
            "Unknown action '{other}'. Use 'upload', 'share', 'delete', 'cleanup', or 'logout'."
        )),
    }
}

fn upload_gdrive(
    policy: &NodePolicy,
    args: &Value,
    account: Option<&str>,
) -> Result<Value, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let paths = string_array(args.get("paths"))?;
    let pack_zip = truthy(args.get("pack_zip"));
    let chunks = args
        .get("chunks")
        .and_then(json_i64)
        .unwrap_or(1)
        .clamp(1, MAX_BATCH_CHUNKS as i64) as usize;
    let glob_pattern = args
        .get("glob_pattern")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("*");
    let keep = truthy(args.get("keep"));
    let anyone_with_link = truthy(args.get("anyone_with_link"));
    let share_with_email = match args
        .get("share_with_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(validate_gdrive_email(raw)?),
        None => None,
    };
    let folder_name = args
        .get("folder_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(TRANSFER_FOLDER_NAME)
        .to_string();

    if path.is_none() && paths.is_empty() {
        return Err("path or paths is required for action='upload'".to_string());
    }

    let batch = pack_zip || !paths.is_empty() || chunks > 1;
    let mut single: Option<PathBuf> = None;
    let mut inputs: Vec<PathBuf> = Vec::new();

    if !paths.is_empty() {
        for raw in &paths {
            let source = resolve_existing_path(policy, raw)?;
            if is_inside_protected_config(&source) {
                return Err(
                    "refusing to upload files from the node configuration directory".to_string(),
                );
            }
            inputs.push(source);
        }
    } else if let Some(raw) = &path {
        let source = resolve_existing_path(policy, raw)?;
        if source.is_dir() {
            inputs.push(source);
        } else if source.is_file() {
            if is_inside_protected_config(&source) {
                return Err(
                    "refusing to upload files from the node configuration directory".to_string(),
                );
            }
            if batch {
                inputs.push(source);
            } else {
                single = Some(source);
            }
        } else {
            return Err(format!("path is not a regular file: {raw}"));
        }
    }

    let client = http_client()?;
    let access_token = match get_access_token(&client, account)? {
        AuthState::Authorized(token) => token,
        AuthState::Required(prompt) => return Ok(prompt),
    };
    let folder_id = get_or_create_transfer_folder(&client, &access_token, &folder_name)?;
    if let Some(email) = share_with_email.as_deref() {
        grant_gdrive_email_reader(&client, &access_token, &folder_id, email)?;
    }

    if let Some(source) = single {
        let uploaded = upload_file(&client, &access_token, &source, &folder_id, None, keep)?;
        let file_id = uploaded
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "Drive upload returned no file id".to_string())?;
        let name = uploaded
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                source
                    .file_name()
                    .map(|value| value.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".to_string())
            });
        let size = uploaded
            .get("size")
            .and_then(json_u64)
            .unwrap_or_else(|| fs::metadata(&source).map(|meta| meta.len()).unwrap_or(0));
        let mime_type = uploaded
            .get("mimeType")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| guess_mime(&name).to_string());
        let web_view_link = uploaded
            .get("webViewLink")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://drive.google.com/file/d/{file_id}/view"));
        if anyone_with_link {
            grant_gdrive_anyone_reader(&client, &access_token, file_id)?;
        }
        let mut result = json!({
            "status": "ok",
            "file_id": file_id,
            "name": name,
            "size_bytes": size,
            "mime_type": mime_type,
            "web_view_link": web_view_link,
            "folder_name": folder_name,
            "ephemeral": !keep
        });
        if let Some(acc) = account {
            result["account"] = Value::String(acc.to_string());
        }
        if let Some(email) = share_with_email.as_deref() {
            result["shared_with_email"] = Value::String(email.to_string());
        }
        let account_arg = account
            .map(|acc| format!("account='{acc}', "))
            .unwrap_or_default();
        if anyone_with_link {
            result["anyone_with_link"] = Value::Bool(true);
            result["direct_download_url"] = Value::String(format!(
                "https://drive.google.com/uc?export=download&id={file_id}"
            ));
        } else {
            result["access_hint"] = Value::String(format!(
                "If your Google Drive tool cannot read file_id '{file_id}' (account mismatch), \
                 look up your own Google email and call share_gdrive({account_arg}action='share', \
                 share_with_email='<email>') to trust your account on '{folder_name}', or call \
                 share_gdrive({account_arg}action='share', file_id='{file_id}', anyone_with_link=true) \
                 if you have no Google account."
            ));
        }
        if !keep {
            result["cleanup_hint"] = Value::String(format!(
                "Temporary transfer: call share_gdrive({account_arg}action='delete', file_id='{file_id}') \
                 immediately after downloading into your sandbox."
            ));
        }
        return Ok(result);
    }

    let entries = collect_archive_entries(&inputs, glob_pattern)?;
    if entries.is_empty() {
        return Err("no matching regular files found to pack and upload".to_string());
    }
    let collected_count = entries.len();
    let default_stem = if paths.is_empty() {
        archive_name_stem(&inputs)
    } else {
        "transfer".to_string()
    };
    let archive_name = args
        .get("archive_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or(default_stem);
    let base_name = sanitize_archive_stem(&archive_name);

    let temp_dir = std::env::temp_dir().join(format!(
        "rhm-gdrive-zip-{}-{}",
        std::process::id(),
        random_hex(6)
    ));
    fs::create_dir_all(&temp_dir)
        .map_err(|error| format!("could not create the ZIP staging directory: {error}"))?;
    let zips = pack_entries_into_zip_chunks(entries, chunks, &temp_dir, &base_name);
    let zips = match zips {
        Ok(zips) => zips,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(error);
        }
    };

    let mut batches = Vec::with_capacity(zips.len());
    let mut uploaded_ids = Vec::with_capacity(zips.len());
    let total_chunks = zips.len();
    for (index, zip_path) in zips.iter().enumerate() {
        let upload_name = zip_path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| format!("{base_name}.zip"));
        match upload_file(
            &client,
            &access_token,
            zip_path,
            &folder_id,
            Some(upload_name.as_str()),
            keep,
        ) {
            Ok(uploaded) => {
                let Some(id) = uploaded.get("id").and_then(Value::as_str) else {
                    let _ = fs::remove_dir_all(&temp_dir);
                    return Err("Drive upload returned no file id".to_string());
                };
                let file_id = id.to_string();
                uploaded_ids.push(file_id.clone());
                let web_view_link = uploaded
                    .get("webViewLink")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("https://drive.google.com/file/d/{file_id}/view"));
                let size_bytes = uploaded
                    .get("size")
                    .and_then(json_u64)
                    .unwrap_or_else(|| fs::metadata(zip_path).map(|meta| meta.len()).unwrap_or(0));
                if anyone_with_link {
                    if let Err(error) = grant_gdrive_anyone_reader(&client, &access_token, &file_id)
                    {
                        let _ = fs::remove_dir_all(&temp_dir);
                        return Err(error);
                    }
                }
                let mut batch_entry = json!({
                    "chunk": index + 1,
                    "file_id": file_id,
                    "name": uploaded
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(upload_name.as_str()),
                    "file_count": chunk_file_count(collected_count, total_chunks, index),
                    "size_bytes": size_bytes,
                    "web_view_link": web_view_link
                });
                if anyone_with_link {
                    batch_entry["direct_download_url"] = Value::String(format!(
                        "https://drive.google.com/uc?export=download&id={file_id}"
                    ));
                }
                batches.push(batch_entry);
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(error);
            }
        }
    }
    let _ = fs::remove_dir_all(&temp_dir);

    let mut response = json!({
        "status": "ok",
        "folder_name": folder_name,
        "ephemeral": !keep,
        "total_files": collected_count,
        "batch_count": batches.len(),
        "file_ids": uploaded_ids,
        "batches": batches
    });
    let single_id = response["file_ids"]
        .as_array()
        .filter(|ids| ids.len() == 1)
        .and_then(|ids| ids.first())
        .cloned();
    if let Some(first) = single_id {
        response["file_id"] = first;
    }
    if let Some(acc) = account {
        response["account"] = Value::String(acc.to_string());
    }
    if let Some(email) = share_with_email.as_deref() {
        response["shared_with_email"] = Value::String(email.to_string());
    }
    let account_arg = account
        .map(|acc| format!("account='{acc}', "))
        .unwrap_or_default();
    if anyone_with_link {
        response["anyone_with_link"] = Value::Bool(true);
    } else {
        response["access_hint"] = Value::String(format!(
            "If your Google Drive tool cannot read these file_ids (account mismatch), look up your \
             own Google email and call share_gdrive({account_arg}action='share', share_with_email='<email>') to \
             trust your account on '{folder_name}', or call share_gdrive({account_arg}action='share', \
             file_ids=[...], anyone_with_link=true) if you have no Google account."
        ));
    }
    if !keep {
        response["cleanup_hint"] = Value::String(format!(
            "Temporary transfer: call share_gdrive({account_arg}action='delete', file_ids=...) \
             immediately after your sandbox/subagents finish downloading."
        ));
    }
    Ok(response)
}

fn chunk_file_count(total: usize, chunks: usize, index: usize) -> usize {
    if chunks == 0 {
        return 0;
    }
    let base = total / chunks;
    let remainder = total % chunks;
    base + if index < remainder { 1 } else { 0 }
}

/// Google Drive file IDs are opaque URL path segments. Reject anything that
/// could rewrite the request path or traverse to another API endpoint.
fn validate_gdrive_file_id(file_id: &str) -> Result<(), String> {
    let invalid = file_id.is_empty()
        || file_id.chars().any(char::is_whitespace)
        || file_id.contains('/')
        || file_id.contains('?')
        || file_id.contains('#')
        || file_id.contains("..");
    if invalid {
        return Err(format!(
            "invalid Google Drive file_id (must not contain '/', '?', '#', '..', or whitespace): {file_id:?}"
        ));
    }
    Ok(())
}

fn validate_gdrive_email(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 254
        && !trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        && match trimmed.split_once('@') {
            Some((local, domain)) => {
                !local.is_empty()
                    && !domain.is_empty()
                    && domain.contains('.')
                    && !domain.contains('@')
            }
            None => false,
        };
    if !valid {
        return Err(format!("invalid share_with_email address: {raw:?}"));
    }
    Ok(trimmed.to_string())
}

fn grant_gdrive_email_reader(
    client: &reqwest::blocking::Client,
    access_token: &str,
    target_id: &str,
    email: &str,
) -> Result<Value, String> {
    validate_gdrive_file_id(target_id)?;
    let url = format!("{DRIVE_FILES_URL}/{target_id}/permissions");
    let response = client
        .post(&url)
        .bearer_auth(access_token)
        .query(&[
            ("sendNotificationEmail", "false"),
            ("fields", "id,type,role,emailAddress"),
        ])
        .json(&json!({
            "type": "user",
            "role": "reader",
            "emailAddress": email
        }))
        .send()
        .map_err(|error| format!("Drive share permission request failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    if matches!(status, 200 | 201) {
        return Ok(data);
    }
    let msg = data.to_string().to_ascii_lowercase();
    if status == 400 && (msg.contains("owner") || msg.contains("already")) {
        return Ok(json!({ "already_has_access": true, "emailAddress": email }));
    }
    Err(format!(
        "Failed to share Google Drive target '{target_id}' with {email} ({status}): {data}"
    ))
}

fn grant_gdrive_anyone_reader(
    client: &reqwest::blocking::Client,
    access_token: &str,
    file_id: &str,
) -> Result<Value, String> {
    validate_gdrive_file_id(file_id)?;
    let url = format!("{DRIVE_FILES_URL}/{file_id}/permissions");
    let response = client
        .post(&url)
        .bearer_auth(access_token)
        .query(&[("fields", "id,type,role")])
        .json(&json!({
            "type": "anyone",
            "role": "reader"
        }))
        .send()
        .map_err(|error| format!("Drive public-link permission request failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    if matches!(status, 200 | 201) {
        return Ok(data);
    }
    Err(format!(
        "Failed to enable anyone-with-link access on Google Drive file '{file_id}' ({status}): {data}"
    ))
}

fn share_gdrive_access(args: &Value, account: Option<&str>) -> Result<Value, String> {
    let share_with_email = match args
        .get("share_with_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => Some(validate_gdrive_email(raw)?),
        None => None,
    };
    let anyone_with_link = truthy(args.get("anyone_with_link"));
    if share_with_email.is_none() && !anyone_with_link {
        return Err(
            "action='share' requires share_with_email and/or anyone_with_link=true".to_string(),
        );
    }

    let mut targets: Vec<String> = Vec::new();
    if let Some(id) = args
        .get("file_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        targets.push(id.to_string());
    }
    for id in string_array(args.get("file_ids"))? {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !targets.iter().any(|existing| existing == trimmed) {
            targets.push(trimmed.to_string());
        }
    }
    for id in &targets {
        validate_gdrive_file_id(id)?;
    }
    if anyone_with_link && targets.is_empty() {
        return Err(
            "anyone_with_link=true requires file_id or file_ids (refusing to make the whole transfer folder public)"
                .to_string(),
        );
    }

    let folder_name = args
        .get("folder_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(TRANSFER_FOLDER_NAME);

    let client = http_client()?;
    let access_token = match get_access_token(&client, account)? {
        AuthState::Authorized(token) => token,
        AuthState::Required(prompt) => return Ok(prompt),
    };

    let mut response = json!({
        "ok": true,
        "status": "ok",
        "action": "share"
    });

    if let Some(email) = share_with_email.as_deref() {
        let folder_id = get_or_create_transfer_folder(&client, &access_token, folder_name)?;
        grant_gdrive_email_reader(&client, &access_token, &folder_id, email)?;
        for id in &targets {
            grant_gdrive_email_reader(&client, &access_token, id, email)?;
        }
        response["trusted_email"] = Value::String(email.to_string());
        response["folder_name"] = Value::String(folder_name.to_string());
        response["folder_id"] = Value::String(folder_id);
    }

    if anyone_with_link {
        let mut links = Vec::with_capacity(targets.len());
        for id in &targets {
            grant_gdrive_anyone_reader(&client, &access_token, id)?;
            links.push(json!({
                "file_id": id,
                "web_view_link": format!("https://drive.google.com/file/d/{id}/view"),
                "direct_download_url": format!("https://drive.google.com/uc?export=download&id={id}")
            }));
        }
        response["anyone_with_link"] = Value::Bool(true);
        if links.len() == 1 {
            response["file_id"] = links[0]["file_id"].clone();
            response["web_view_link"] = links[0]["web_view_link"].clone();
            response["direct_download_url"] = links[0]["direct_download_url"].clone();
        }
        response["links"] = Value::Array(links);
    }

    Ok(response)
}

fn delete_gdrive_files(
    file_id: Option<&str>,
    file_ids: &[String],
    account: Option<&str>,
) -> Result<Value, String> {
    let mut targets: Vec<String> = Vec::new();
    if let Some(file_id) = file_id {
        let trimmed = file_id.trim();
        if !trimmed.is_empty() {
            targets.push(trimmed.to_string());
        }
    }
    for file_id in file_ids {
        let trimmed = file_id.trim();
        if !trimmed.is_empty() && !targets.iter().any(|target| target.as_str() == trimmed) {
            targets.push(trimmed.to_string());
        }
    }
    if targets.is_empty() {
        return Err("file_id or file_ids is required for action='delete'".to_string());
    }
    for file_id in &targets {
        validate_gdrive_file_id(file_id)?;
    }

    let client = http_client()?;
    let access_token = match get_access_token(&client, account)? {
        AuthState::Authorized(token) => token,
        AuthState::Required(prompt) => return Ok(prompt),
    };

    let mut deleted = Vec::new();
    let mut failed = Vec::new();
    for file_id in targets {
        let url = format!("{DRIVE_FILES_URL}/{file_id}");
        let response = client
            .delete(url.as_str())
            .bearer_auth(&access_token)
            .send()
            .map_err(|error| format!("Drive delete request failed: {error}"))?;
        let status = response.status().as_u16();
        if matches!(status, 200 | 204 | 404) {
            deleted.push(Value::String(file_id));
        } else {
            let (_, data) = parse_response(response)?;
            failed.push(json!({ "file_id": file_id, "status": status, "error": data }));
        }
    }

    Ok(json!({
        "ok": true,
        "status": if failed.is_empty() { "ok" } else { "partial" },
        "deleted_count": deleted.len(),
        "deleted": deleted,
        "failed": failed
    }))
}

fn cleanup_gdrive_transfers(
    max_age_hours: f64,
    folder_name: &str,
    account: Option<&str>,
) -> Result<Value, String> {
    let client = http_client()?;
    let access_token = match get_access_token(&client, account)? {
        AuthState::Authorized(token) => token,
        AuthState::Required(prompt) => return Ok(prompt),
    };
    let folder_id = get_or_create_transfer_folder(&client, &access_token, folder_name)?;

    let cutoff = Duration::try_from_secs_f64(max_age_hours.max(0.0) * 3_600.0)
        .ok()
        .and_then(|age| SystemTime::now().checked_sub(age))
        .unwrap_or(UNIX_EPOCH);
    let cutoff = format_rfc3339_utc(cutoff);
    let query = format!(
        "'{folder_id}' in parents and trashed = false and createdTime < '{cutoff}' \
         and appProperties has {{ key='rhm_ephemeral' and value='1' }}"
    );
    let response = client
        .get(DRIVE_FILES_URL)
        .bearer_auth(&access_token)
        .query(&[
            ("q", query.as_str()),
            ("fields", "files(id,name)"),
            ("pageSize", "100"),
        ])
        .send()
        .map_err(|error| format!("Drive cleanup listing failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    if status != 200 {
        return Err(format!("failed to list old transfer files: {data}"));
    }

    let mut deleted = Vec::new();
    if let Some(files) = data.get("files").and_then(Value::as_array) {
        for item in files {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let url = format!("{DRIVE_FILES_URL}/{id}");
            let response = client
                .delete(url.as_str())
                .bearer_auth(&access_token)
                .send()
                .map_err(|error| format!("Drive cleanup delete failed: {error}"))?;
            if matches!(response.status().as_u16(), 200 | 204) {
                deleted.push(json!({
                    "id": id,
                    "name": item.get("name").and_then(Value::as_str).unwrap_or_default()
                }));
            }
        }
    }

    Ok(json!({
        "ok": true,
        "status": "ok",
        "action": "cleanup",
        "deleted_count": deleted.len(),
        "cleaned": deleted.len(),
        "deleted": deleted
    }))
}

fn gdrive_logout(account: Option<&str>) -> Result<Value, String> {
    let token_path = gdrive_token_path_for(account);
    if !token_path.is_file() {
        return Ok(json!({
            "ok": true,
            "status": "not_authenticated",
            "action": "logout",
            "cleaned": 0,
            "revoked_remotely": false,
            "token_deleted": false,
            "note": "not_authenticated"
        }));
    }

    let token = load_token(&token_path);
    let mut revoked = false;
    if let Some(token) = token.as_ref() {
        let refresh = token.get("refresh_token").and_then(Value::as_str);
        let access = token.get("access_token").and_then(Value::as_str);
        let revoke = refresh
            .or(access)
            .map(|value| (value.to_string(), http_client()));
        if let Some((value, Ok(client))) = revoke {
            let status = post_form(&client, REVOKE_URL, &[("token", value)])
                .ok()
                .map(|(status, _)| status);
            revoked = status == Some(200);
        }
    }
    match fs::remove_file(&token_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not delete the Google Drive token: {error}")),
    }
    Ok(json!({
        "ok": true,
        "status": "ok",
        "action": "logout",
        "revoked_remotely": revoked,
        "token_deleted": true
    }))
}

fn get_access_token(
    client: &reqwest::blocking::Client,
    account: Option<&str>,
) -> Result<AuthState, String> {
    let token_path = gdrive_token_path_for(account);
    if let Some(token) = load_token(&token_path) {
        let expires_at = token
            .get("expires_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let fresh_access = token
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|access| !access.is_empty() && expires_at > now_epoch_f64());
        if let Some(access) = fresh_access {
            return Ok(AuthState::Authorized(access.to_string()));
        }
        if let Some(refresh) = token
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            match refresh_access_token(client, refresh, &token_path) {
                Ok(Some(access)) => return Ok(AuthState::Authorized(access)),
                Ok(None) => {
                    let _ = fs::remove_file(&token_path);
                }
                Err(error) => return Err(error),
            }
        }
    }

    Ok(AuthState::Required(start_device_flow(client, account)?))
}

fn refresh_access_token(
    client: &reqwest::blocking::Client,
    refresh_token: &str,
    token_path: &Path,
) -> Result<Option<String>, String> {
    let auth = load_gdrive_auth_config()?;
    let mut form = vec![
        ("refresh_token", refresh_token.to_string()),
        ("grant_type", "refresh_token".to_string()),
    ];
    if let GDriveAuthConfig::Direct {
        client_id,
        client_secret,
    } = &auth
    {
        form.push(("client_id", client_id.clone()));
        form.push(("client_secret", client_secret.clone()));
    }
    let token_url = auth.token_url();
    let (status, data) = post_form(client, &token_url, &form)?;
    if status == 200 {
        let access = data
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(access) = access {
            save_token_to_path(&data, Some(refresh_token), token_path)?;
            return Ok(Some(access));
        }
    }
    if data.get("error").and_then(Value::as_str) == Some("invalid_grant") {
        return Ok(None);
    }
    Err(format!("Failed to refresh Google Drive token: {data}"))
}

fn start_device_flow(
    client: &reqwest::blocking::Client,
    account: Option<&str>,
) -> Result<Value, String> {
    let auth = load_gdrive_auth_config()?;
    let mut form = vec![("scope", DRIVE_FILE_SCOPE.to_string())];
    if let GDriveAuthConfig::Direct { client_id, .. } = &auth {
        form.push(("client_id", client_id.clone()));
    }
    let device_code_url = auth.device_code_url();
    let (status, data) = post_form(client, &device_code_url, &form)?;
    if status != 200 {
        return Err(format!("Failed to start Google Device Flow: {data}"));
    }
    let device_code = data
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Failed to start Google Device Flow: {data}"))?
        .to_string();
    let user_code = data
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let verification_url = data
        .get("verification_url")
        .and_then(Value::as_str)
        .or_else(|| data.get("verification_uri").and_then(Value::as_str))
        .unwrap_or("https://www.google.com/device")
        .to_string();
    let expires_in = data
        .get("expires_in")
        .and_then(json_i64)
        .unwrap_or(1_800)
        .max(1);
    let interval = data.get("interval").and_then(json_i64).unwrap_or(5).max(5);
    let token_path = gdrive_token_path_for(account);
    let message = match account {
        Some(email) => format!(
            "Google Drive authorization is required for {email}. Open {verification_url} on any \
             device, sign in specifically with {email}, enter code {user_code}, approve drive.file \
             access, then retry share_gdrive with account='{email}'."
        ),
        None => format!(
            "Google Drive authorization is required. Open {verification_url} on any device, \
             enter code {user_code}, approve drive.file access, then retry share_gdrive."
        ),
    };

    let poll_slot = try_acquire_poll_slot(&GDRIVE_OAUTH_POLL_ACTIVE, MAX_GDRIVE_OAUTH_POLL_THREADS)
        .ok_or_else(|| {
            "Google Drive OAuth authorization is already in progress; \
             please complete or wait for the active device flow before starting another"
                .to_string()
        })?;
    let generation = GDRIVE_OAUTH_POLL_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);

    let poll_client = client.clone();
    let poll_device_code = device_code;
    let poll_token_path = token_path.clone();
    thread::Builder::new()
        .name("rhm-gdrive-oauth-poll".to_string())
        .spawn(move || {
            let _slot = poll_slot;
            poll_device_token(
                poll_client,
                auth,
                poll_device_code,
                interval,
                expires_in,
                generation,
                poll_token_path,
            );
        })
        .map_err(|error| format!("could not start the Google OAuth polling thread: {error}"))?;

    let mut prompt = json!({
        "status": "auth_required",
        "verification_url": verification_url,
        "user_code": user_code,
        "expires_in": expires_in,
        "token_storage_path": token_path.to_string_lossy(),
        "message": message
    });
    if let Some(email) = account {
        prompt["account"] = Value::String(email.to_string());
    }
    Ok(prompt)
}

fn poll_device_token(
    client: reqwest::blocking::Client,
    auth: GDriveAuthConfig,
    device_code: String,
    interval: i64,
    expires_in: i64,
    generation: u64,
    token_path: PathBuf,
) {
    let token_url = auth.token_url();
    poll_device_token_with(
        client,
        auth,
        device_code,
        interval,
        expires_in,
        generation,
        &GDRIVE_OAUTH_POLL_GENERATION,
        &token_url,
        Duration::from_millis(250),
        Some(&token_path),
    );
}

#[allow(clippy::too_many_arguments)]
fn poll_device_token_with(
    client: reqwest::blocking::Client,
    auth: GDriveAuthConfig,
    device_code: String,
    mut interval: i64,
    expires_in: i64,
    generation: u64,
    generation_counter: &AtomicU64,
    token_url: &str,
    sleep_step: Duration,
    token_path: Option<&Path>,
) {
    let deadline = now_epoch_f64() + expires_in as f64;
    while now_epoch_f64() < deadline {
        if generation_counter.load(Ordering::Acquire) != generation {
            return;
        }
        let total_sleep = Duration::from_secs(interval.max(5) as u64);
        let sleep_start = std::time::Instant::now();
        while sleep_start.elapsed() < total_sleep {
            if generation_counter.load(Ordering::Acquire) != generation {
                return;
            }
            let remaining = total_sleep.saturating_sub(sleep_start.elapsed());
            thread::sleep(remaining.min(sleep_step));
        }
        if generation_counter.load(Ordering::Acquire) != generation {
            return;
        }
        let mut form = vec![
            ("device_code", device_code.clone()),
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code".to_string(),
            ),
        ];
        if let GDriveAuthConfig::Direct {
            client_id,
            client_secret,
        } = &auth
        {
            form.push(("client_id", client_id.clone()));
            form.push(("client_secret", client_secret.clone()));
        }
        let result = post_form(&client, token_url, &form);
        let Ok((status, data)) = result else {
            continue;
        };
        if generation_counter.load(Ordering::Acquire) != generation {
            return;
        }
        if status == 200 && data.get("access_token").and_then(Value::as_str).is_some() {
            let _ = match token_path {
                Some(p) => save_token_to_path(&data, None, p),
                None => save_token(&data, None),
            };
            return;
        }
        match data.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval += 5;
            }
            Some("access_denied") | Some("expired_token") => return,
            _ => return,
        }
    }
}

fn load_gdrive_auth_config() -> Result<GDriveAuthConfig, String> {
    if let (Ok(client_id), Ok(client_secret)) = (
        std::env::var("RHM_GDRIVE_CLIENT_ID"),
        std::env::var("RHM_GDRIVE_CLIENT_SECRET"),
    ) {
        let client_id = client_id.trim().to_string();
        let client_secret = client_secret.trim().to_string();
        if !client_id.is_empty() && !client_secret.is_empty() {
            return Ok(GDriveAuthConfig::Direct {
                client_id,
                client_secret,
            });
        }
    }

    if let Ok(proxy_url) = std::env::var("RHM_GDRIVE_OAUTH_PROXY_URL") {
        if !proxy_url.trim().is_empty() {
            return Ok(GDriveAuthConfig::Proxy {
                base_url: normalize_oauth_proxy_url(&proxy_url)?,
            });
        }
    }

    let mut candidates = vec![gdrive_config_dir().join("gdrive_client.json")];
    let legacy = home_dir()
        .join(".remote-harness-mcp")
        .join("gdrive_client.json");
    if legacy != candidates[0] {
        candidates.push(legacy);
    }
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let data: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("invalid {}: {error}", path.display()))?;
        let section = data
            .get("installed")
            .or_else(|| data.get("web"))
            .unwrap_or(&data);
        let client_id = section
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let client_secret = section
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if !client_id.is_empty() && !client_secret.is_empty() {
            return Ok(GDriveAuthConfig::Direct {
                client_id,
                client_secret,
            });
        }
        let proxy_url = section
            .get("oauth_proxy_url")
            .or_else(|| section.get("proxy_url"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if !proxy_url.is_empty() {
            return Ok(GDriveAuthConfig::Proxy {
                base_url: normalize_oauth_proxy_url(proxy_url)?,
            });
        }
    }

    if let Some(proxy_url) = BUILTIN_GDRIVE_OAUTH_PROXY_URL {
        if !proxy_url.trim().is_empty() {
            return Ok(GDriveAuthConfig::Proxy {
                base_url: normalize_oauth_proxy_url(proxy_url)?,
            });
        }
    }

    Err(format!(
        "Google Drive OAuth is not configured. Set RHM_GDRIVE_OAUTH_PROXY_URL to a \
         stateless OAuth proxy, or provide your own Google OAuth credentials via \
         RHM_GDRIVE_CLIENT_ID and RHM_GDRIVE_CLIENT_SECRET or gdrive_client.json in {}.",
        gdrive_config_dir().display()
    ))
}

/// Escape a value embedded in a single-quoted Google Drive `q` expression.
/// Backslashes are escaped first so they cannot consume the quote escape.
fn escape_gdrive_query_literal(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

fn get_or_create_transfer_folder(
    client: &reqwest::blocking::Client,
    access_token: &str,
    folder_name: &str,
) -> Result<String, String> {
    let safe_name = escape_gdrive_query_literal(folder_name);
    let query =
        format!("name = '{safe_name}' and mimeType = '{DRIVE_FOLDER_MIME}' and trashed = false");
    let response = client
        .get(DRIVE_FILES_URL)
        .bearer_auth(access_token)
        .query(&[
            ("q", query.as_str()),
            ("fields", "files(id,name)"),
            ("pageSize", "1"),
        ])
        .send()
        .map_err(|error| format!("Drive folder lookup failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    if status == 200 {
        let existing = data
            .get("files")
            .and_then(Value::as_array)
            .and_then(|files| files.first())
            .and_then(|file| file.get("id"))
            .and_then(Value::as_str);
        if let Some(folder_id) = existing {
            return Ok(folder_id.to_string());
        }
    }

    let metadata = json!({
        "name": folder_name,
        "mimeType": DRIVE_FOLDER_MIME
    });
    let response = client
        .post(DRIVE_FILES_URL)
        .bearer_auth(access_token)
        .query(&[("fields", "id")])
        .json(&metadata)
        .send()
        .map_err(|error| format!("Drive folder creation failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    let created = if matches!(status, 200 | 201) {
        data.get("id").and_then(Value::as_str)
    } else {
        None
    };
    if let Some(folder_id) = created {
        return Ok(folder_id.to_string());
    }
    Err(format!("Failed to create folder '{folder_name}': {data}"))
}

fn upload_file(
    client: &reqwest::blocking::Client,
    access_token: &str,
    file_path: &Path,
    folder_id: &str,
    upload_name: Option<&str>,
    keep: bool,
) -> Result<Value, String> {
    let name = upload_name
        .map(str::to_string)
        .or_else(|| {
            file_path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "file".to_string());
    let mime_type = guess_mime(&name);
    let bytes = fs::read(file_path)
        .map_err(|error| format!("could not read {}: {error}", file_path.display()))?;
    let metadata = json!({
        "name": name,
        "parents": [folder_id],
        "appProperties": { "rhm_ephemeral": if keep { "0" } else { "1" } }
    });
    let boundary = format!("rhm_{}", random_hex(16));
    let mut body = Vec::with_capacity(bytes.len() + 512);
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(metadata.to_string().as_bytes());
    body.extend_from_slice(
        format!("\r\n--{boundary}\r\nContent-Type: {mime_type}\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let response = client
        .post(DRIVE_UPLOAD_URL)
        .bearer_auth(access_token)
        .query(&[
            ("uploadType", "multipart"),
            ("fields", "id,name,size,mimeType,webViewLink"),
        ])
        .header(
            "content-type",
            format!("multipart/related; boundary={boundary}"),
        )
        .body(body)
        .send()
        .map_err(|error| format!("Drive upload failed: {error}"))?;
    let (status, data) = parse_response(response)?;
    if !matches!(status, 200 | 201) || data.get("id").and_then(Value::as_str).is_none() {
        return Err(format!("Multipart upload failed ({status}): {data}"));
    }
    Ok(data)
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("remote-harness-mcp-rs/0.1")
        .build()
        .map_err(|error| format!("could not build the HTTP client: {error}"))
}

fn post_form(
    client: &reqwest::blocking::Client,
    url: &str,
    form: &[(&str, String)],
) -> Result<(u16, Value), String> {
    let response = client
        .post(url)
        .form(form)
        .send()
        .map_err(|error| format!("HTTP request to {url} failed: {error}"))?;
    parse_response(response)
}

fn parse_response(response: reqwest::blocking::Response) -> Result<(u16, Value), String> {
    let status = response.status().as_u16();
    let text = response
        .text()
        .map_err(|error| format!("could not read the HTTP response: {error}"))?;
    if text.trim().is_empty() {
        return Ok((status, json!({})));
    }
    let data = match serde_json::from_str(&text) {
        Ok(data) => data,
        Err(_) => json!({ "error": text }),
    };
    Ok((status, data))
}

fn load_token(path: &Path) -> Option<Value> {
    if !path.is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value.is_object().then_some(value)
}

fn save_token(token_data: &Value, existing_refresh: Option<&str>) -> Result<(), String> {
    save_token_to_path(token_data, existing_refresh, &gdrive_token_path())
}

fn save_token_to_path(
    token_data: &Value,
    existing_refresh: Option<&str>,
    path: &Path,
) -> Result<(), String> {
    let access_token = token_data
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| "OAuth token response did not include access_token".to_string())?;
    let expires_in = token_data
        .get("expires_in")
        .and_then(json_i64)
        .unwrap_or(3_600);
    let expires_at = now_epoch_f64() + (expires_in.saturating_sub(60)).max(60) as f64;
    let refresh_token = token_data
        .get("refresh_token")
        .and_then(Value::as_str)
        .or(existing_refresh);
    let record = json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "scope": token_data
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or(DRIVE_FILE_SCOPE),
        "token_type": token_data
            .get("token_type")
            .and_then(Value::as_str)
            .unwrap_or("Bearer"),
        "expires_at": expires_at,
        "updated_at": now_epoch_f64() as i64
    });
    let raw = serde_json::to_vec_pretty(&record)
        .map_err(|error| format!("could not serialize the Google Drive token: {error}"))?;
    atomic_write_private(path, &raw)
}

fn atomic_write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    let file_name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "token".to_string());
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", random_hex(8)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("could not create {}: {error}", temporary.display()))?;
    if let Err(error) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write the Google Drive token: {error}"));
    }
    drop(file);

    if fs::rename(&temporary, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&temporary, path).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            format!("could not replace the Google Drive token: {error}")
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Token path: `MESH_GDRIVE_TOKEN_FILE` wins (used by tests), otherwise
/// `~/.config/remote-harness-mcp/gdrive_token.json`.
pub fn gdrive_token_path() -> PathBuf {
    if let Ok(value) = std::env::var("MESH_GDRIVE_TOKEN_FILE") {
        let value = value.trim();
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    gdrive_config_dir().join("gdrive_token.json")
}

/// Resolve the token path for an optional Google account email.
/// When `account` is `Some(email)`, stores an isolated token file
/// `gdrive_token_<sanitized_email>.json` in `gdrive_config_dir()`.
pub fn gdrive_token_path_for(account: Option<&str>) -> PathBuf {
    let Some(email) = account.map(str::trim).filter(|value| !value.is_empty()) else {
        return gdrive_token_path();
    };
    let slug: String = email
        .to_ascii_lowercase()
        .replace('@', "_at_")
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let slug = slug.trim_matches(|ch| matches!(ch, '.' | '_' | '-'));
    if slug.is_empty() {
        return gdrive_token_path();
    }
    gdrive_config_dir().join(format!("gdrive_token_{slug}.json"))
}

/// Alias for [`gdrive_token_path`].
pub fn token_path() -> PathBuf {
    gdrive_token_path()
}

fn gdrive_config_dir() -> PathBuf {
    if let Ok(value) = std::env::var("MESH_CONFIG_DIR") {
        let value = value.trim();
        if !value.is_empty() {
            return expand_user_path(value);
        }
    }
    home_dir().join(".config").join("remote-harness-mcp")
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE")?;
            let path = std::env::var_os("HOMEPATH")?;
            Some(PathBuf::from(drive).join(path))
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number as i64))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn string_array(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .ok_or_else(|| "'paths'/'file_ids' must be an array of strings".to_string())?;
    Ok(array
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect())
}

fn guess_mime(name: &str) -> &'static str {
    let extension = Path::new(name)
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "application/javascript",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// ZIP packing
// ---------------------------------------------------------------------------

struct ArchiveEntry {
    path: PathBuf,
    arcname: String,
}

/// Pack files and/or directories into one or more Deflated ZIP archives.
///
/// Directories are walked recursively. `chunks` is clamped to
/// `1..=32` and to the number of collected files. Returns the created ZIP paths
/// in chunk order.
pub fn pack_paths_into_zip_chunks<I, P, O, S>(
    paths: I,
    chunks: usize,
    out_dir: O,
    archive_name: S,
) -> Result<Vec<PathBuf>, String>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
    O: AsRef<Path>,
    S: AsRef<str>,
{
    let inputs: Vec<PathBuf> = paths
        .into_iter()
        .map(|path| path.as_ref().to_path_buf())
        .collect();
    let entries = collect_archive_entries(&inputs, "*")?;
    if entries.is_empty() {
        return Err("no files found to pack".to_string());
    }
    pack_entries_into_zip_chunks(entries, chunks, out_dir.as_ref(), archive_name.as_ref())
}

fn collect_archive_entries(
    inputs: &[PathBuf],
    glob_pattern: &str,
) -> Result<Vec<ArchiveEntry>, String> {
    let matcher = build_glob(glob_pattern)?;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    for input in inputs {
        let canonical = fs::canonicalize(input)
            .map_err(|error| format!("path not found: {}: {error}", input.display()))?;
        // SEC-05: refuse to archive sensitive credential/config inputs.
        // `check_read_path` applies the same rule as `NodePolicy::check_read`.
        crate::policy::check_read_path(&canonical)?;
        if canonical.is_file() {
            if is_inside_protected_config(&canonical) {
                return Err(
                    "refusing to upload files from the node configuration directory".to_string(),
                );
            }
            push_archive_entry(&mut entries, &mut seen, canonical, String::new());
        } else if canonical.is_dir() {
            if is_inside_protected_config(&canonical) {
                return Err("refusing to upload the node configuration directory".to_string());
            }
            let prefix = canonical
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            walk_archive_dir(
                &canonical,
                &canonical,
                &prefix,
                matcher.as_ref(),
                &mut entries,
                &mut seen,
            )?;
        }
    }

    if entries.is_empty() {
        return Err("No matching regular files found to pack and upload.".to_string());
    }
    Ok(entries)
}

/// True for Windows reparse points, including NTFS directory junctions. Junctions
/// are not reported by `FileType::is_symlink`, so archive walking must check the
/// file attributes explicitly to avoid traversing outside the source tree.
#[cfg(windows)]
fn is_windows_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .unwrap_or(true)
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_path: &Path) -> bool {
    false
}

fn walk_archive_dir(
    dir: &Path,
    root: &Path,
    prefix: &str,
    matcher: Option<&globset::GlobMatcher>,
    entries: &mut Vec<ArchiveEntry>,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), String> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|error| format!("could not read {}: {error}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();

    for child in children {
        let Ok(file_type) = fs::symlink_metadata(&child).map(|meta| meta.file_type()) else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        // NTFS directory junctions are reparse points too, but are not
        // `is_symlink`, so they must be rejected explicitly (SEC-05 escape).
        if is_windows_reparse_point(&child) {
            continue;
        }
        if file_type.is_dir() {
            walk_archive_dir(&child, root, prefix, matcher, entries, seen)?;
            continue;
        }
        if !file_type.is_file() || is_inside_protected_config(&child) {
            continue;
        }
        // SEC-05: never archive nested sensitive files (credentials, node
        // state). Skipped exactly like symlinks; direct inputs are refused
        // outright in `collect_archive_entries`.
        if crate::policy::check_read_path(&child).is_err() {
            continue;
        }
        let relative = child.strip_prefix(root).unwrap_or(&child);
        let relative = relative.to_string_lossy().replace('\\', "/");
        let file_name = child
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let matches_glob = matcher
            .is_none_or(|matcher| matcher.is_match(&relative) || matcher.is_match(&file_name));
        if !matches_glob {
            continue;
        }
        let arcname = if prefix.is_empty() {
            relative
        } else {
            format!("{prefix}/{relative}")
        };
        push_archive_entry(entries, seen, child, arcname);
    }
    Ok(())
}

fn push_archive_entry(
    entries: &mut Vec<ArchiveEntry>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    arcname: String,
) {
    if !seen.insert(path.clone()) {
        return;
    }
    let arcname = if arcname.is_empty() {
        path.file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string())
    } else {
        arcname
    };
    entries.push(ArchiveEntry { path, arcname });
}

fn build_glob(pattern: &str) -> Result<Option<globset::GlobMatcher>, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "*" {
        return Ok(None);
    }
    let glob = globset::Glob::new(pattern)
        .map_err(|error| format!("invalid glob_pattern '{pattern}': {error}"))?;
    Ok(Some(glob.compile_matcher()))
}

fn pack_entries_into_zip_chunks(
    entries: Vec<ArchiveEntry>,
    chunks: usize,
    out_dir: &Path,
    archive_name: &str,
) -> Result<Vec<PathBuf>, String> {
    if entries.is_empty() {
        return Err("no files found to pack".to_string());
    }
    fs::create_dir_all(out_dir)
        .map_err(|error| format!("could not create {}: {error}", out_dir.display()))?;

    let stem = sanitize_archive_stem(archive_name);
    let chunk_count = chunks.clamp(1, MAX_BATCH_CHUNKS).min(entries.len().max(1));
    let mut buckets: Vec<Vec<ArchiveEntry>> = (0..chunk_count).map(|_| Vec::new()).collect();
    for (index, entry) in entries.into_iter().enumerate() {
        buckets[index % chunk_count].push(entry);
    }
    buckets.retain(|bucket| !bucket.is_empty());
    let total = buckets.len();

    let mut created = Vec::with_capacity(total);
    for (index, bucket) in buckets.into_iter().enumerate() {
        let file_name = if total == 1 {
            format!("{stem}.zip")
        } else {
            format!("{stem}_batch_{}_of_{}.zip", index + 1, total)
        };
        let zip_path = out_dir.join(file_name);
        write_zip(&bucket, &zip_path)?;
        created.push(zip_path);
    }
    Ok(created)
}

fn write_zip(entries: &[ArchiveEntry], zip_path: &Path) -> Result<(), String> {
    let file = File::create(zip_path)
        .map_err(|error| format!("could not create {}: {error}", zip_path.display()))?;
    let mut writer = ZipWriter::new(file);
    let mut used_names: HashSet<String> = HashSet::new();

    for entry in entries {
        // SEC-05 defense in depth: a sensitive file must never reach the
        // ZipWriter, whatever the collection layer decided.
        crate::policy::check_read_path(&entry.path)?;
        let mut arcname = sanitize_arcname(&entry.arcname);
        if !used_names.insert(arcname.clone()) {
            let (stem, extension) = match arcname.rsplit_once('.') {
                Some((stem, extension)) => (stem.to_string(), format!(".{extension}")),
                None => (arcname.clone(), String::new()),
            };
            let mut counter = 1;
            loop {
                let candidate = format!("{stem}_{counter}{extension}");
                if used_names.insert(candidate.clone()) {
                    arcname = candidate;
                    break;
                }
                counter += 1;
            }
        }

        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);
        writer
            .start_file(arcname.as_str(), options)
            .map_err(|error| format!("could not add {arcname} to the ZIP: {error}"))?;
        let mut source = File::open(&entry.path)
            .map_err(|error| format!("could not read {}: {error}", entry.path.display()))?;
        io::copy(&mut source, &mut writer)
            .map_err(|error| format!("could not write {arcname} to the ZIP: {error}"))?;
    }
    writer
        .finish()
        .map_err(|error| format!("could not finish {}: {error}", zip_path.display()))?;
    Ok(())
}

fn sanitize_arcname(value: &str) -> String {
    let normalized = value.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            continue;
        }
        parts.push(segment.to_string());
    }
    if parts.is_empty() {
        "file".to_string()
    } else {
        parts.join("/")
    }
}

fn sanitize_archive_stem(value: &str) -> String {
    let base = value
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("transfer")
        .trim()
        .to_string();
    let mut stem = String::with_capacity(base.len());
    for character in base.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            stem.push(character);
        } else {
            stem.push('_');
        }
    }
    if stem.to_ascii_lowercase().ends_with(".zip") {
        let length = stem.len() - 4;
        stem.truncate(length);
    }
    let stem = stem.trim_matches(['.', '_', '-']).to_string();
    if stem.is_empty() {
        "transfer".to_string()
    } else {
        stem
    }
}

fn archive_name_stem(inputs: &[PathBuf]) -> String {
    inputs
        .first()
        .and_then(|path| path.file_stem())
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "transfer".to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-shares-{label}-{}-{}",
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

    fn policy_for(dir: &Path) -> NodePolicy {
        NodePolicy {
            workspace: dir.to_path_buf(),
            ..NodePolicy::default()
        }
    }

    fn unique_name(label: &str) -> String {
        format!(
            "test-{label}-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn http_get(port: u16, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to share");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .expect("write request");
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        let text = String::from_utf8_lossy(&raw).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[test]
    fn tool_definitions_include_all_share_tools_and_gdrive_arguments() {
        let definitions = share_tool_definitions();
        let names: Vec<&str> = definitions.iter().map(|tool| tool.name).collect();
        for expected in [
            "share_file",
            "serve_dir",
            "share_list",
            "unshare",
            "share_gdrive",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }

        let schema = |name: &str| {
            &definitions
                .iter()
                .find(|tool| tool.name == name)
                .expect("tool present")
                .input_schema
        };
        assert_eq!(schema("share_file")["required"], json!(["path"]));
        assert_eq!(schema("serve_dir")["required"], json!(["path"]));
        assert_eq!(schema("unshare")["required"], json!(["name"]));
        assert_eq!(schema("share_gdrive")["required"], json!(["account"]));
        assert_eq!(
            schema("share_gdrive")["properties"]["action"]["enum"],
            json!(["upload", "share", "delete", "cleanup", "logout"])
        );
        for key in [
            "path",
            "paths",
            "glob_pattern",
            "chunks",
            "pack_zip",
            "archive_name",
            "folder_name",
            "keep",
            "file_id",
            "file_ids",
            "account",
            "share_with_email",
            "anyone_with_link",
            "max_age_hours",
        ] {
            assert!(
                schema("share_gdrive")["properties"].get(key).is_some(),
                "missing share_gdrive property {key}"
            );
        }
    }

    #[test]
    fn share_file_lifecycle_serves_and_revokes_bytes() {
        let dir = TestDir::new("file-lifecycle");
        let source = dir.path.join("hello world.txt");
        fs::write(&source, b"share me").expect("write source");
        let policy = policy_for(&dir.path);
        let name = unique_name("file");

        let published = share_file(
            &policy,
            &json!({ "path": source.to_string_lossy(), "name": name.clone() }),
        )
        .expect("publish file");
        assert_eq!(published["ok"], true);
        let slug = published["slug"].as_str().expect("slug").to_string();
        assert!(slug.starts_with(&format!("{name}-")));
        let secret = slug.rsplit_once('-').expect("slug secret").1;
        assert_eq!(secret.len(), SHARE_SECRET_BYTES * 2);
        assert!(secret
            .chars()
            .all(|character| character.is_ascii_hexdigit()));
        assert!(published["url"].as_str().expect("url").contains(&slug));

        let local_url = published["local_url"].as_str().expect("local url");
        let port: u16 = local_url
            .split(':')
            .nth(2)
            .and_then(|value| value.split('/').next())
            .and_then(|value| value.parse().ok())
            .expect("local port");
        let (status, body) = http_get(port, "/hello%20world.txt");
        assert_eq!(status, 200);
        assert_eq!(body, "share me");

        // A file share is a copy: changing the source must not change the
        // published bytes.
        fs::write(&source, b"changed after publish").expect("mutate source");
        let (status, body) = http_get(port, "/hello%20world.txt");
        assert_eq!(status, 200);
        assert_eq!(body, "share me");

        let (status, body) = http_get(port, &format!("/{slug}/hello%20world.txt"));
        assert_eq!(status, 200);
        assert_eq!(body, "share me");

        let listed = share_list().expect("list shares");
        let entry = listed["shares"]
            .as_array()
            .expect("shares")
            .iter()
            .find(|entry| entry["slug"].as_str() == Some(slug.as_str()))
            .expect("published share listed");
        assert_eq!(entry["running"], true);
        assert_eq!(entry["kind"], "file");
        assert_eq!(entry["size_bytes"], 8);

        let removed = unshare(&policy, json!({ "name": name })).expect("unshare");
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["slug"], slug);
        assert_eq!(removed["server_stopped"], true);
        assert_eq!(removed["files_removed"], true);

        let after = share_list().expect("list after unshare");
        assert!(after["shares"]
            .as_array()
            .expect("shares")
            .iter()
            .all(|entry| entry["slug"].as_str() != Some(slug.as_str())));
    }

    #[test]
    fn serve_dir_lifecycle_and_traversal_protection() {
        let dir = TestDir::new("dir-lifecycle");
        let root = dir.path.join("public");
        fs::create_dir_all(&root).expect("create root");
        fs::write(root.join("visible.txt"), b"visible").expect("write visible");
        fs::write(root.join("index.html"), b"<h1>index</h1>").expect("write index");
        fs::write(dir.path.join("secret.txt"), b"top-secret").expect("write secret");
        let policy = policy_for(&dir.path);
        let name = unique_name("dir");

        let served = serve_dir(
            &policy,
            &json!({ "path": root.to_string_lossy(), "name": name.clone() }),
        )
        .expect("serve dir");
        assert_eq!(served["ok"], true);
        let slug = served["slug"].as_str().expect("slug").to_string();
        let local_url = served["local_url"].as_str().expect("local url");
        let port: u16 = local_url
            .split(':')
            .nth(2)
            .and_then(|value| value.split('/').next())
            .and_then(|value| value.parse().ok())
            .expect("local port");

        let (status, body) = http_get(port, "/");
        assert_eq!(status, 200);
        assert!(body.contains("index"));

        let (status, body) = http_get(port, "/visible.txt");
        assert_eq!(status, 200);
        assert_eq!(body, "visible");

        for traversal in ["/../secret.txt", "/%2e%2e/secret.txt", "/..%5csecret.txt"] {
            let (status, body) = http_get(port, traversal);
            assert_eq!(status, 404, "traversal was not rejected: {traversal}");
            assert!(!body.contains("top-secret"));
        }
        assert!(resolve_share_path(&root, "../secret.txt").is_none());
        assert!(safe_join(&root, "..%2fsecret.txt").is_none());

        let listed = share_list().expect("list");
        assert!(listed["shares"]
            .as_array()
            .expect("shares")
            .iter()
            .any(|entry| entry["slug"].as_str() == Some(slug.as_str()) && entry["kind"] == "dir"));

        let removed = unshare(&policy, json!({ "slug": slug })).expect("unshare");
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["files_removed"], false);
        assert!(root.join("visible.txt").is_file());
    }

    #[test]
    fn read_only_policy_blocks_mutating_share_actions() {
        let dir = TestDir::new("read-only");
        let source = dir.path.join("file.txt");
        fs::write(&source, b"x").expect("write source");
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            ..NodePolicy::default()
        };

        let file_error = share_file(
            &policy,
            &json!({ "path": source.to_string_lossy(), "name": "read-only-file" }),
        )
        .unwrap_err();
        assert!(file_error.contains("read-only"), "{file_error}");

        let dir_error = serve_dir(
            &policy,
            &json!({ "path": dir.path.to_string_lossy(), "name": "read-only-dir" }),
        )
        .unwrap_err();
        assert!(dir_error.contains("read-only"), "{dir_error}");

        let unshare_error = unshare(&policy, json!({ "name": "anything" })).unwrap_err();
        assert!(unshare_error.contains("read-only"), "{unshare_error}");

        let gdrive_error = share_gdrive(&policy, &json!({ "action": "cleanup" })).unwrap_err();
        assert!(gdrive_error.contains("read-only"), "{gdrive_error}");

        assert!(share_list().is_ok());
    }

    #[test]
    fn share_gdrive_requires_account_and_never_falls_back_to_shared_token() {
        let dir = TestDir::new("gdrive-require-account");
        let policy = policy_for(&dir.path);
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("MESH_CONFIG_DIR");
        std::env::set_var("MESH_CONFIG_DIR", dir.path.as_os_str());
        // Even when a legacy shared gdrive_token.json exists on disk, omitting `account` must fail.
        fs::write(
            dir.path.join("gdrive_token.json"),
            r#"{"access_token":"legacy","expires_at":9999999999.0}"#,
        )
        .expect("write legacy token");

        let err = share_gdrive(&policy, &json!({ "action": "cleanup" })).unwrap_err();
        assert!(
            err.contains("missing required parameter 'account'"),
            "{err}"
        );

        let err =
            share_gdrive(&policy, &json!({ "action": "upload", "account": "   " })).unwrap_err();
        assert!(
            err.contains("missing required parameter 'account'"),
            "{err}"
        );

        // A different account with no isolated token file must not see the legacy token.
        let other = share_gdrive(
            &policy,
            &json!({ "action": "cleanup", "account": "other@example.com" }),
        )
        .expect("cleanup with isolated account");
        assert_eq!(other["status"], "not_authenticated");
        assert_eq!(other["account"], "other@example.com");

        match previous {
            Some(value) => std::env::set_var("MESH_CONFIG_DIR", value),
            None => std::env::remove_var("MESH_CONFIG_DIR"),
        }
    }

    #[test]
    fn share_gdrive_cleanup_and_logout_return_not_authenticated_without_token() {
        let dir = TestDir::new("gdrive-no-token");
        let policy = policy_for(&dir.path);
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("MESH_CONFIG_DIR");
        std::env::set_var("MESH_CONFIG_DIR", dir.path.as_os_str());
        let expected_token = dir.path.join("gdrive_token_user_at_example.com.json");
        assert!(!expected_token.exists());
        assert_eq!(
            gdrive_token_path_for(Some("user@example.com")),
            expected_token
        );

        let cleanup = share_gdrive(
            &policy,
            &json!({ "action": "cleanup", "account": "user@example.com" }),
        )
        .expect("cleanup must not start OAuth");
        assert_eq!(cleanup["ok"], true);
        assert_eq!(cleanup["status"], "not_authenticated");
        assert_eq!(cleanup["action"], "cleanup");
        assert_eq!(cleanup["account"], "user@example.com");
        assert_eq!(cleanup["cleaned"], 0);

        let logout = share_gdrive(
            &policy,
            &json!({ "action": "logout", "account": "user@example.com" }),
        )
        .expect("logout must not start OAuth");
        assert_eq!(logout["ok"], true);
        assert_eq!(logout["status"], "not_authenticated");
        assert_eq!(logout["action"], "logout");
        assert_eq!(logout["account"], "user@example.com");
        assert_eq!(logout["token_deleted"], false);

        match previous {
            Some(value) => std::env::set_var("MESH_CONFIG_DIR", value),
            None => std::env::remove_var("MESH_CONFIG_DIR"),
        }
    }

    #[test]
    fn share_gdrive_share_action_validates_inputs_without_network() {
        let policy = NodePolicy::default();
        let err = share_gdrive(
            &policy,
            &json!({ "action": "share", "account": "owner@example.com" }),
        )
        .unwrap_err();
        assert!(err.contains("share_with_email"), "{err}");

        let err = share_gdrive(
            &policy,
            &json!({ "action": "share", "account": "owner@example.com", "share_with_email": "not-an-email" }),
        )
        .unwrap_err();
        assert!(err.contains("invalid share_with_email"), "{err}");

        let err = share_gdrive(
            &policy,
            &json!({ "action": "share", "account": "owner@example.com", "anyone_with_link": true }),
        )
        .unwrap_err();
        assert!(err.contains("file_id"), "{err}");

        let err = share_gdrive(
            &policy,
            &json!({ "action": "share", "account": "owner@example.com", "file_id": "../bad", "anyone_with_link": true }),
        )
        .unwrap_err();
        assert!(err.contains("invalid Google Drive file_id"), "{err}");
    }

    #[test]
    fn share_gdrive_delete_requires_file_ids_without_network() {
        let policy = NodePolicy::default();
        let error = share_gdrive(
            &policy,
            &json!({ "action": "delete", "account": "owner@example.com" }),
        )
        .unwrap_err();
        assert!(
            error.contains("file_id") || error.contains("file_ids"),
            "{error}"
        );
    }

    #[test]
    fn share_gdrive_load_auth_config_supports_byok_and_proxy_without_embedded_secrets() {
        let dir = TestDir::new("gdrive-creds");
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let prev_id = std::env::var_os("RHM_GDRIVE_CLIENT_ID");
        let prev_secret = std::env::var_os("RHM_GDRIVE_CLIENT_SECRET");
        let prev_proxy = std::env::var_os("RHM_GDRIVE_OAUTH_PROXY_URL");
        let prev_cfg = std::env::var_os("MESH_CONFIG_DIR");
        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");

        std::env::remove_var("RHM_GDRIVE_CLIENT_ID");
        std::env::remove_var("RHM_GDRIVE_CLIENT_SECRET");
        std::env::remove_var("RHM_GDRIVE_OAUTH_PROXY_URL");
        std::env::set_var("MESH_CONFIG_DIR", dir.path.as_os_str());
        std::env::set_var("HOME", dir.path.as_os_str());
        std::env::set_var("USERPROFILE", dir.path.as_os_str());

        let has_builtin_proxy = BUILTIN_GDRIVE_OAUTH_PROXY_URL
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);

        let result_without_env = load_gdrive_auth_config();
        if !has_builtin_proxy {
            let err = result_without_env
                .expect_err("must error when no env, file, or builtin proxy exists");
            assert!(err.contains("RHM_GDRIVE_OAUTH_PROXY_URL"), "{err}");
            assert!(err.contains("RHM_GDRIVE_CLIENT_ID"), "{err}");
            assert!(err.contains("RHM_GDRIVE_CLIENT_SECRET"), "{err}");
            assert!(err.contains("gdrive_client.json"), "{err}");
        } else {
            assert!(matches!(
                result_without_env,
                Ok(GDriveAuthConfig::Proxy { .. })
            ));
        }

        let cfg_file = dir.path.join("gdrive_client.json");
        fs::write(
            &cfg_file,
            r#"{"oauth_proxy_url": "https://oauth.example.com/"}"#,
        )
        .expect("write proxy json");
        let from_file = load_gdrive_auth_config().expect("proxy json should load");
        assert_eq!(
            from_file,
            GDriveAuthConfig::Proxy {
                base_url: "https://oauth.example.com".to_string()
            }
        );

        std::env::set_var("RHM_GDRIVE_OAUTH_PROXY_URL", "http://insecure.example.com");
        assert!(load_gdrive_auth_config().is_err());

        std::env::set_var(
            "RHM_GDRIVE_OAUTH_PROXY_URL",
            "https://proxy.rhm.workers.dev/",
        );
        let from_env_proxy = load_gdrive_auth_config().expect("env proxy should load");
        assert_eq!(
            from_env_proxy,
            GDriveAuthConfig::Proxy {
                base_url: "https://proxy.rhm.workers.dev".to_string()
            }
        );
        assert_eq!(
            from_env_proxy.device_code_url(),
            "https://proxy.rhm.workers.dev/device/code"
        );
        assert_eq!(
            from_env_proxy.token_url(),
            "https://proxy.rhm.workers.dev/token"
        );

        std::env::set_var("RHM_GDRIVE_CLIENT_ID", "test-client-id");
        std::env::set_var("RHM_GDRIVE_CLIENT_SECRET", "test-client-secret");
        let runtime = load_gdrive_auth_config().expect("runtime env credentials should load");
        assert_eq!(
            runtime,
            GDriveAuthConfig::Direct {
                client_id: "test-client-id".to_string(),
                client_secret: "test-client-secret".to_string(),
            }
        );

        let restore = |key: &str, value: Option<std::ffi::OsString>| match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        };
        restore("RHM_GDRIVE_CLIENT_ID", prev_id);
        restore("RHM_GDRIVE_CLIENT_SECRET", prev_secret);
        restore("RHM_GDRIVE_OAUTH_PROXY_URL", prev_proxy);
        restore("MESH_CONFIG_DIR", prev_cfg);
        restore("HOME", prev_home);
        restore("USERPROFILE", prev_userprofile);
    }

    #[test]
    fn pack_paths_into_zip_chunks_creates_real_deflated_archives() {
        let dir = TestDir::new("zip-chunks");
        let out = dir.path.join("zips");
        let mut paths = Vec::new();
        for index in 0..5 {
            let path = dir.path.join(format!("file-{index}.txt"));
            fs::write(&path, format!("payload-{index}")).expect("write chunk input");
            paths.push(path);
        }

        let zips = pack_paths_into_zip_chunks(&paths, 2, &out, "bundle.zip").expect("pack chunks");
        assert_eq!(zips.len(), 2);
        assert!(zips[0].is_file());
        assert!(zips[1].is_file());
        assert!(zips[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("bundle_batch_1_of_2.zip"));
        assert!(zips[1]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("bundle_batch_2_of_2.zip"));

        let mut total_entries = 0;
        let mut names = HashSet::new();
        for zip_path in &zips {
            let file = File::open(zip_path).expect("open zip");
            let mut archive = zip::ZipArchive::new(file).expect("read zip");
            total_entries += archive.len();
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index).expect("zip entry");
                let name = entry.name().expect("zip entry name").to_string();
                assert!(!name.contains(".."));
                let mut content = String::new();
                entry.read_to_string(&mut content).expect("read zip entry");
                assert!(content.starts_with("payload-"));
                names.insert(name);
            }
        }
        assert_eq!(total_entries, 5);
        assert_eq!(names.len(), 5);
    }

    #[test]
    fn pack_paths_expands_directories_recursively() {
        let dir = TestDir::new("zip-dir");
        let source = dir.path.join("tree");
        fs::create_dir_all(source.join("nested")).expect("create tree");
        fs::write(source.join("a.txt"), b"a").expect("write a");
        fs::write(source.join("nested/b.txt"), b"b").expect("write b");
        let out = dir.path.join("out");

        let zips = pack_paths_into_zip_chunks([source], 1, &out, "tree").expect("pack tree");
        assert_eq!(zips.len(), 1);
        let mut archive = zip::ZipArchive::new(File::open(&zips[0]).expect("open")).expect("read");
        let mut names = Vec::new();
        for index in 0..archive.len() {
            names.push(
                archive
                    .by_index(index)
                    .expect("entry")
                    .name()
                    .expect("zip entry name")
                    .to_string(),
            );
        }
        names.sort();
        assert_eq!(
            names,
            vec!["tree/a.txt".to_string(), "tree/nested/b.txt".to_string()]
        );
    }

    // ------------------------------------------------------------------
    // SEC-05: sensitive paths cannot be shared, archived, or uploaded
    // ------------------------------------------------------------------

    fn fake_home_with_credentials(label: &str) -> (TestDir, PathBuf) {
        let dir = TestDir::new(label);
        let home = dir.path.join("home");
        std::fs::create_dir_all(home.join(".ssh")).expect("create .ssh");
        std::fs::create_dir_all(home.join("projects")).expect("create projects");
        std::fs::write(home.join(".ssh/id_rsa"), b"PRIVATE KEY").expect("write key");
        std::fs::write(home.join("projects/notes.md"), b"ok").expect("write notes");
        (dir, home)
    }

    /// Points HOME/USERPROFILE at `home` for the duration of the returned
    /// guard's scope. Must be held together with the shared home-env lock.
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

    #[test]
    fn shares_refuse_sensitive_sources() {
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, home) = fake_home_with_credentials("sensitive-share");
        let _env = ScopedHomeEnv::install(&home);
        std::fs::write(dir.path.join(".mcp_token"), b"token").expect("write token");
        let policy = policy_for(&dir.path);

        let key = home.join(".ssh/id_rsa").to_string_lossy().to_string();
        let error = share_file(&policy, &json!({ "path": key })).unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        let ssh_dir = home.join(".ssh").to_string_lossy().to_string();
        let error = serve_dir(&policy, &json!({ "path": ssh_dir })).unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        let token = dir.path.join(".mcp_token").to_string_lossy().to_string();
        let error = share_file(&policy, &json!({ "path": token })).unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");
    }

    #[test]
    fn resolve_existing_path_blocks_sensitive_targets_and_symlinks() {
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, home) = fake_home_with_credentials("sensitive-resolve");
        let _env = ScopedHomeEnv::install(&home);
        let policy = policy_for(&dir.path);

        let key = home.join(".ssh/id_rsa").to_string_lossy().to_string();
        let error = resolve_existing_path(&policy, &key).unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        // `~` expansion resolves through the same guard.
        let error = resolve_existing_path(&policy, "~/.ssh/id_rsa").unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        // Ordinary paths keep resolving (the share lifecycle suites cover the
        // benign case end-to-end); a symlink that hides a sensitive target is
        // rejected via the canonicalized re-check.
        #[cfg(unix)]
        {
            let link = dir.path.join("looks-harmless.txt");
            std::os::unix::fs::symlink(home.join(".ssh/id_rsa"), &link).expect("create symlink");
            let error = resolve_existing_path(&policy, &link.to_string_lossy()).unwrap_err();
            assert!(error.contains("sensitive path"), "{error}");
        }
    }

    #[test]
    fn zip_packing_blocks_sensitive_entries() {
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, home) = fake_home_with_credentials("sensitive-zip");
        let _env = ScopedHomeEnv::install(&home);
        std::fs::create_dir_all(home.join("proj/.tsnet-state")).expect("create tsnet state");
        std::fs::write(home.join("readme.txt"), b"ok").expect("write readme");
        std::fs::write(home.join("proj/orchestrator.json"), b"{}").expect("write config");
        std::fs::write(home.join("proj/.tsnet-state/state.json"), b"{}")
            .expect("write tsnet state");

        // Direct sensitive inputs are refused outright.
        let out = dir.path.join("out");
        let key = home.join(".ssh/id_rsa");
        let error = pack_paths_into_zip_chunks([key.clone()], 1, &out, "keys").unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");
        let ssh_dir = home.join(".ssh");
        let error = pack_paths_into_zip_chunks([ssh_dir], 1, &out, "keys").unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        // Nested sensitive entries are skipped; everything else is archived.
        let zips =
            pack_paths_into_zip_chunks([home.clone()], 1, &out, "bundle").expect("pack home");
        assert_eq!(zips.len(), 1);
        let mut archive =
            zip::ZipArchive::new(File::open(&zips[0]).expect("open zip")).expect("read zip");
        let mut names = Vec::new();
        for index in 0..archive.len() {
            names.push(
                archive
                    .by_index(index)
                    .expect("zip entry")
                    .name()
                    .expect("zip entry name")
                    .to_string(),
            );
        }
        names.sort();
        assert!(names.contains(&"home/readme.txt".to_string()), "{names:?}");
        assert!(
            names.contains(&"home/projects/notes.md".to_string()),
            "{names:?}"
        );
        for name in &names {
            assert!(!name.contains("id_rsa"), "sensitive file archived: {name}");
            assert!(
                !name.contains("orchestrator.json"),
                "sensitive file archived: {name}"
            );
            assert!(
                !name.contains(".tsnet-state"),
                "sensitive state archived: {name}"
            );
        }
    }

    #[test]
    fn upload_gdrive_refuses_sensitive_inputs_before_auth() {
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, home) = fake_home_with_credentials("sensitive-gdrive");
        let _env = ScopedHomeEnv::install(&home);
        let policy = policy_for(&dir.path);

        // Path resolution happens before any OAuth/Drive network call, so a
        // sensitive input is refused without touching the network.
        let key = home.join(".ssh/id_rsa").to_string_lossy().to_string();
        let error = share_gdrive(
            &policy,
            &json!({ "action": "upload", "account": "user@example.com", "paths": [key.clone()] }),
        )
        .unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");

        let error = share_gdrive(
            &policy,
            &json!({ "action": "upload", "account": "user@example.com", "path": key }),
        )
        .unwrap_err();
        assert!(error.contains("sensitive path"), "{error}");
    }

    #[test]
    fn share_requests_never_serve_sensitive_files() {
        let dir = TestDir::new("sensitive-serve");
        let root = dir.path.join("root");
        fs::create_dir_all(root.join(".tsnet-state")).expect("create tsnet state");
        fs::write(root.join("ok.txt"), b"ok").expect("write ok");
        fs::write(root.join("orchestrator.json"), b"{}").expect("write config");
        fs::write(root.join(".tsnet-state/state.json"), b"{}").expect("write state");

        assert!(resolve_share_path(&root, "/ok.txt").is_some());
        assert!(resolve_share_path(&root, "/orchestrator.json").is_none());
        assert!(resolve_share_path(&root, "/.tsnet-state/state.json").is_none());

        // Directory listings hide the sensitive entries as well.
        let html = render_directory_listing_html(&root, "/").expect("render listing");
        assert!(html.contains("ok.txt"), "{html}");
        assert!(!html.contains("orchestrator.json"), "{html}");
        assert!(!html.contains("tsnet-state"), "{html}");
    }

    #[test]
    fn share_requests_block_protected_source_files_inside_a_serve_dir() {
        let dir = TestDir::new("protected-serve");
        let root = dir.path.join("site");
        fs::create_dir_all(&root).expect("create share root");
        fs::write(root.join("index.html"), b"<html>ok</html>").expect("write index");

        for name in [".env", "secrets.db", "web.token"] {
            fs::write(root.join(name), b"secret").expect("write protected source");
            assert!(
                resolve_share_path(&root, &format!("/{name}")).is_none(),
                "{name} was served from a serve_dir root"
            );
        }
        assert!(resolve_share_path(&root, "/index.html").is_some());

        let html = render_directory_listing_html(&root, "/").expect("render listing");
        assert!(html.contains("index.html"), "{html}");
        for name in [".env", "secrets.db", "web.token"] {
            assert!(!html.contains(name), "{name} was listed: {html}");
        }
    }

    #[test]
    fn serve_dir_refuses_protected_source_files() {
        let dir = TestDir::new("protected-source");
        let root = dir.path.join("credentials.db");
        fs::create_dir_all(&root).expect("create protected source dir");

        let error = serve_dir(
            &policy_for(&dir.path),
            &json!({ "path": root.to_string_lossy() }),
        )
        .expect_err("protected sources must not be published");
        assert!(error.contains("refusing to publish"), "{error}");
    }

    #[test]
    fn share_index_is_refused_when_it_resolves_to_a_sensitive_path() {
        let _guard = crate::policy::TEST_HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, home) = fake_home_with_credentials("sensitive-index");
        let _env = ScopedHomeEnv::install(&home);

        let benign = dir.path.join("site");
        fs::create_dir_all(&benign).expect("create site");
        fs::write(benign.join("index.html"), b"<html></html>").expect("write index");
        assert!(resolve_share_index(&benign).is_some());

        let sensitive = home.join(".ssh");
        fs::write(sensitive.join("index.html"), b"secret index").expect("write sensitive index");
        assert!(resolve_share_index(&sensitive).is_none());
    }

    #[test]
    fn share_index_resolves_non_canonical_directory() {
        let dir = TestDir::new("non-canonical-index");
        let site = dir.path.join("site");
        let sibling = dir.path.join("sibling");
        fs::create_dir_all(&site).expect("create site");
        fs::create_dir_all(&sibling).expect("create sibling");
        let index = site.join("index.html");
        fs::write(&index, b"<html></html>").expect("write index");

        let non_canonical = sibling.join("..").join("site");
        assert_eq!(
            resolve_share_index(&non_canonical),
            Some(fs::canonicalize(&index).expect("canonicalize index"))
        );
    }

    #[test]
    fn gdrive_file_ids_and_folder_names_are_validated_and_escaped() {
        for invalid in ["", "../escape", "a/b", "a?b", "a#fragment", "a b"] {
            assert!(
                validate_gdrive_file_id(invalid).is_err(),
                "accepted unsafe file id {invalid:?}"
            );
        }
        for valid in ["file-id_123", "0B1234567890"] {
            assert!(
                validate_gdrive_file_id(valid).is_ok(),
                "rejected safe file id {valid:?}"
            );
        }

        assert_eq!(
            escape_gdrive_query_literal(r"back\slash'quote"),
            r"back\\slash\'quote"
        );
        assert_eq!(escape_gdrive_query_literal("plain name"), "plain name");
    }

    #[cfg(windows)]
    #[test]
    fn archive_walk_skips_windows_directory_junctions() {
        let dir = TestDir::new("junction");
        let source = dir.path.join("source");
        let outside = dir.path.join("outside");
        fs::create_dir_all(&source).expect("create source");
        fs::create_dir_all(&outside).expect("create outside");
        fs::write(source.join("keep.txt"), b"keep").expect("write keep");
        fs::write(outside.join("secret.txt"), b"secret").expect("write secret");

        let link = source.join("escape");
        let created = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !created {
            // Junction creation can be unavailable in constrained CI accounts.
            return;
        }

        let entries = collect_archive_entries(&[source], "*").expect("collect archive entries");
        assert!(entries
            .iter()
            .any(|entry| entry.arcname.ends_with("keep.txt")));
        assert!(
            entries
                .iter()
                .all(|entry| !entry.arcname.contains("secret.txt")),
            "junction target was archived: {:?}",
            entries
                .iter()
                .map(|entry| entry.arcname.clone())
                .collect::<Vec<_>>()
        );
    }

    // ------------------------------------------------------------------
    // Share server shutdown (no busy-polling accept loop)
    // ------------------------------------------------------------------

    #[test]
    fn share_servers_shut_down_promptly_even_when_idle() {
        let dir = TestDir::new("server-stop-idle");
        let root = dir.path.join("public");
        fs::create_dir_all(&root).expect("create root");

        let slug = unique_name("stop-idle");
        let server = start_share_server(root, slug).expect("start share server");
        // No request at all: the accept loop is blocked inside accept(), and
        // the shutdown probe must wake it immediately instead of waiting for
        // a poll interval or the next client request.
        let started = std::time::Instant::now();
        assert!(stop_server(Some(server)));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "idle shutdown took {elapsed:?}"
        );
    }

    #[test]
    fn share_servers_serve_and_shut_down_promptly_and_stop_accepting() {
        let dir = TestDir::new("server-stop");
        let root = dir.path.join("public");
        fs::create_dir_all(&root).expect("create root");
        fs::write(root.join("a.txt"), b"a").expect("write file");

        let slug = unique_name("stop");
        let server = start_share_server(root.clone(), slug).expect("start share server");
        let port = server.port;

        // A request issued right after startup must be served immediately:
        // the accept loop is blocked in accept(), not parked on a timer.
        let (status, body) = http_get(port, "/a.txt");
        assert_eq!(status, 200);
        assert_eq!(body, "a");

        let started = std::time::Instant::now();
        assert!(stop_server(Some(server)));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown should not wait for a poll interval, took {elapsed:?}"
        );

        // The listener socket is gone: new connections are refused.
        let mut refused = false;
        for _ in 0..100 {
            if TcpStream::connect(("127.0.0.1", port)).is_err() {
                refused = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(refused, "port {port} still accepts after shutdown");
    }

    #[test]
    fn gdrive_oauth_poll_caps_active_threads_and_exits_when_superseded() {
        let active = AtomicUsize::new(0);
        let slot1 = try_acquire_poll_slot(&active, MAX_GDRIVE_OAUTH_POLL_THREADS)
            .expect("first slot must succeed");
        assert_eq!(active.load(Ordering::Acquire), 1);

        let slot2 = try_acquire_poll_slot(&active, MAX_GDRIVE_OAUTH_POLL_THREADS)
            .expect("second slot must succeed");
        assert_eq!(active.load(Ordering::Acquire), 2);

        assert!(
            try_acquire_poll_slot(&active, MAX_GDRIVE_OAUTH_POLL_THREADS).is_none(),
            "third concurrent poll thread must be refused while 2 are active"
        );

        drop(slot1);
        assert_eq!(active.load(Ordering::Acquire), 1);
        let slot3 = try_acquire_poll_slot(&active, MAX_GDRIVE_OAUTH_POLL_THREADS)
            .expect("slot must be reusable once dropped");
        assert_eq!(active.load(Ordering::Acquire), 2);
        drop(slot2);
        drop(slot3);
        assert_eq!(active.load(Ordering::Acquire), 0);

        // Bind a local listener that would accept any unexpected HTTP poll attempt.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test listener");
        let port = listener.local_addr().unwrap().port();
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");

        let gen = Arc::new(AtomicU64::new(1));
        let gen_bg = Arc::clone(&gen);
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}/token");

        let started = std::time::Instant::now();
        let handle = thread::spawn(move || {
            poll_device_token_with(
                client,
                GDriveAuthConfig::Direct {
                    client_id: "cid".to_string(),
                    client_secret: "csec".to_string(),
                },
                "dcode".to_string(),
                5,
                60,
                1,
                &gen_bg,
                &url,
                Duration::from_millis(15),
                None,
            );
        });

        // Advance generation so the poll thread sees it has been superseded and exits promptly.
        thread::sleep(Duration::from_millis(30));
        gen.store(2, Ordering::Release);
        handle.join().expect("poll thread must exit cleanly");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "superseded poll thread took {:?} to exit",
            started.elapsed()
        );
        assert!(
            listener.accept().is_err(),
            "superseded poll thread must not send token HTTP requests"
        );
    }
}
