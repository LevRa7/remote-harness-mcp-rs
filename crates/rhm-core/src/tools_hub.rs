//! Local MCP server registry and Skills directory manager (`Tools` tab).
//!
//! Persists configuration in `<default_config_dir>/tools_hub.json`:
//! - User-added local MCP servers (`stdio` or local `http`) exposed by `rhm-node`
//!   at `<active-tunnel-base-url>/mcp/<id>` (Tailscale Funnel, Cloudflare, or Localhost).
//! - Configurable Skills directory (defaulting to `<default_config_dir>/skills`)
//!   with live auto-discovery of `<name>/SKILL.md` folders and `<name>.md` files,
//!   plus per-skill enable/disable and delete controls.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TOOLS_HUB_REVISION: AtomicU64 = AtomicU64::new(1);

/// Monotonic revision bumped whenever Tools Hub config (MCP servers or skills) changes.
pub fn state_revision() -> u64 {
    TOOLS_HUB_REVISION.load(Ordering::Relaxed)
}

pub fn bump_revision() -> u64 {
    TOOLS_HUB_REVISION.fetch_add(1, Ordering::Relaxed) + 1
}

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::policy::default_config_dir;

pub const TOOLS_HUB_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpExposeMode {
    #[default]
    OnDemand,
    Inline,
}

impl McpExposeMode {
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "on_demand" | "ondemand" | "on-demand" => Ok(Self::OnDemand),
            "inline" => Ok(Self::Inline),
            other => Err(format!(
                "invalid expose_mode '{other}'; expected 'on_demand' or 'inline'"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OnDemand => "on_demand",
            Self::Inline => "inline",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalMcpServer {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub expose_mode: McpExposeMode,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub api_key: String,
    /// Optional harness ID when dynamically imported (e.g. `"claude_code"`, `"codex"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsHubConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_dir: Option<String>,
    #[serde(default)]
    pub disabled_skills: BTreeSet<String>,
    #[serde(default)]
    pub mcp_servers: Vec<LocalMcpServer>,
    /// External harnesses with 1-click import enabled (e.g. `"opencode"`, `"codex"`, `"claude_code"`).
    #[serde(default)]
    pub imported_harnesses: BTreeSet<String>,
    /// Per-item disabled overrides for imported MCP servers.
    #[serde(default)]
    pub disabled_mcps: BTreeSet<String>,
    /// Stable per-endpoint API keys generated for imported MCP servers.
    #[serde(default)]
    pub imported_mcp_api_keys: BTreeMap<String, String>,
    /// Per-server `expose_mode` overrides (applies to imported MCP servers as well as overrides).
    #[serde(default)]
    pub mcp_expose_modes: BTreeMap<String, McpExposeMode>,
}

fn default_schema_version() -> u32 {
    TOOLS_HUB_SCHEMA_VERSION
}

impl Default for ToolsHubConfig {
    fn default() -> Self {
        Self {
            schema_version: TOOLS_HUB_SCHEMA_VERSION,
            skills_dir: None,
            disabled_skills: BTreeSet::new(),
            mcp_servers: Vec::new(),
            imported_harnesses: BTreeSet::new(),
            disabled_mcps: BTreeSet::new(),
            imported_mcp_api_keys: BTreeMap::new(),
            mcp_expose_modes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub is_dir: bool,
    pub enabled: bool,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSnapshot {
    pub id: String,
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
    #[serde(default)]
    pub expose_mode: McpExposeMode,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// Auto-generated per-endpoint API key (`Authorization: Bearer <api_key>` or `X-API-Key`).
    pub api_key: String,
    /// Public or local exposed MCP endpoint URL under the active tunnel.
    pub endpoint_url: String,
    /// Relative path mounted on `rhm-node` (`/mcp/<id>`).
    pub endpoint_path: String,
    /// Runtime status: `"disabled"`, `"idle"`, `"running"`, or `"error"`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToolsHubSnapshot {
    pub skills_dir: String,
    pub default_skills_dir: String,
    pub is_default_skills_dir: bool,
    pub skills_dir_exists: bool,
    pub skills: Vec<SkillEntry>,
    pub mcp_servers: Vec<McpServerSnapshot>,
    pub enabled_mcp_count: usize,
    pub enabled_skill_count: usize,
    #[serde(default)]
    pub harness_imports: Vec<crate::harness_import::HarnessImportSummary>,
}

/// Default config file path: `<default_config_dir>/tools_hub.json`.
pub fn default_tools_hub_config_path() -> PathBuf {
    default_config_dir().join("tools_hub.json")
}

/// Default skills directory: `<default_config_dir>/skills`.
pub fn default_skills_dir() -> PathBuf {
    default_config_dir().join("skills")
}

/// Normalize a user-supplied name or slug into a URL-safe MCP endpoint slug.
pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if (c == '-' || c == '_' || c == ' ' || c == '.') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 48 {
        out.truncate(48);
        while out.ends_with('-') {
            out.pop();
        }
    }
    out
}

/// Validate a `LocalMcpServer` before saving.
pub fn validate_mcp_server(server: &mut LocalMcpServer) -> Result<(), String> {
    server.name = server.name.trim().to_string();
    if server.name.is_empty() {
        return Err("MCP server name cannot be empty".to_string());
    }
    let raw_id = if server.id.trim().is_empty() {
        server.name.as_str()
    } else {
        server.id.as_str()
    };
    let slug = sanitize_slug(raw_id);
    if slug.is_empty() {
        return Err("MCP server slug must contain letters or digits".to_string());
    }
    if matches!(
        slug.as_str(),
        "sse" | "messages" | "health" | "share" | "api" | "local"
    ) {
        return Err(format!("slug '{slug}' is reserved"));
    }
    server.id = slug;

    match server.transport {
        McpTransport::Stdio => {
            server.command = server.command.trim().to_string();
            if server.command.is_empty() {
                return Err("stdio MCP server requires a non-empty command".to_string());
            }
            server.url = None;
            if let Some(ref cwd) = server.cwd {
                let trimmed = cwd.trim();
                server.cwd = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
        }
        McpTransport::Http => {
            let url = server
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "http MCP server requires a non-empty url".to_string())?;
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err("http MCP server url must start with http:// or https://".to_string());
            }
            server.url = Some(url.to_string());
            server.command.clear();
            server.args.clear();
            server.cwd = None;
        }
    }
    Ok(())
}

pub fn load_config_from(path: &Path) -> ToolsHubConfig {
    if !path.exists() {
        return ToolsHubConfig::default();
    }
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str::<ToolsHubConfig>(&raw).unwrap_or_default(),
        Err(_) => ToolsHubConfig::default(),
    }
}

pub fn save_config_to(path: &Path, cfg: &ToolsHubConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
    }
    let data = serde_json::to_vec_pretty(cfg)
        .map_err(|e| format!("failed to serialize tools_hub config: {e}"))?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    write_private_file(&tmp, &data)?;
    if let Err(err) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to persist {}: {err}", path.display()));
    }
    bump_revision();
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync {}: {e}", path.display()))?;
    Ok(())
}

fn replace_file(tmp: &Path, target: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, target) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) if target.exists() => {
            fs::remove_file(target)?;
            fs::rename(tmp, target)
        }
        Err(e) => Err(e),
    }
}

pub fn load_config() -> ToolsHubConfig {
    load_config_from(&default_tools_hub_config_path())
}

pub fn save_config(cfg: &ToolsHubConfig) -> Result<(), String> {
    save_config_to(&default_tools_hub_config_path(), cfg)
}

/// Resolve the effective skills directory and ensure the default directory exists.
pub fn effective_skills_dir(cfg: &ToolsHubConfig) -> PathBuf {
    if let Some(custom) = cfg
        .skills_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(custom);
    }
    let def = default_skills_dir();
    let _ = fs::create_dir_all(&def);
    def
}

/// Parse optional YAML frontmatter (`name:` and `description:`) from a Markdown skill file.
fn parse_skill_metadata(fallback_id: &str, content: &str) -> (String, String) {
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;

    let trimmed = content.trim_start_matches('\u{feff}');
    let mut body = trimmed;

    if let Some(rest) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    {
        if let Some(end_idx) = rest.find("\n---").or_else(|| rest.find("\r\n---")) {
            let fm = &rest[..end_idx];
            for line in fm.lines() {
                let l = line.trim();
                if let Some(val) = l.strip_prefix("name:") {
                    let v = val.trim().trim_matches('"').trim_matches('\'').trim();
                    if !v.is_empty() {
                        name = Some(v.to_string());
                    }
                } else if let Some(val) = l.strip_prefix("description:") {
                    let v = val.trim().trim_matches('"').trim_matches('\'').trim();
                    if !v.is_empty() {
                        description = Some(v.to_string());
                    }
                }
            }
            let after = &rest[end_idx..];
            body = after
                .strip_prefix("\r\n---")
                .or_else(|| after.strip_prefix("\n---"))
                .unwrap_or(after);
        }
    }

    if description.is_none() {
        for line in body.lines() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') || l.starts_with("---") {
                continue;
            }
            let snippet: String = l.chars().take(180).collect();
            description = Some(snippet);
            break;
        }
    }

    (
        name.unwrap_or_else(|| fallback_id.to_string()),
        description.unwrap_or_default(),
    )
}

/// Maximum directory recursion depth when scanning for nested category skill folders
/// (e.g., Hermes' `<skills>/<category>/<skill>/SKILL.md`).
const MAX_SKILL_SCAN_DEPTH: usize = 4;

/// Live-scan `dir` for skills:
/// - `<dir>/<name>/SKILL.md` (directory skill)
/// - `<dir>/<category>/.../<name>/SKILL.md` (nested category directory skill, e.g. Hermes)
/// - `<dir>/<name>.md` (single-file markdown skill at the top level)
pub fn scan_skills_in_dir(dir: &Path, disabled: &BTreeSet<String>) -> Vec<SkillEntry> {
    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut prefix = Vec::new();
    scan_skills_recursive(dir, 0, &mut prefix, disabled, &mut seen_ids, &mut out);
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn scan_skills_recursive(
    dir: &Path,
    depth: usize,
    prefix: &mut Vec<String>,
    disabled: &BTreeSet<String>,
    seen_ids: &mut BTreeSet<String>,
    out: &mut Vec<SkillEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    // Sort entries for deterministic ID assignment when two categories contain the same skill folder name.
    let mut sorted: Vec<_> = entries.flatten().collect();
    sorted.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());

    for entry in sorted {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with('.') {
            continue;
        }

        if path.is_dir() {
            let skill_md = path.join("SKILL.md");
            let skill_md_lower = path.join("skill.md");
            let target = if skill_md.is_file() {
                Some(skill_md)
            } else if skill_md_lower.is_file() {
                Some(skill_md_lower)
            } else {
                None
            };
            if let Some(md_path) = target {
                let id = if seen_ids.insert(file_name.clone()) {
                    file_name
                } else {
                    let qualified = if prefix.is_empty() {
                        file_name.clone()
                    } else {
                        format!("{}-{}", prefix.join("-"), file_name)
                    };
                    if !seen_ids.insert(qualified.clone()) {
                        continue;
                    }
                    qualified
                };
                let content = fs::read_to_string(&md_path).unwrap_or_default();
                let size_bytes = fs::metadata(&md_path).map(|m| m.len()).unwrap_or(0);
                let (name, description) = parse_skill_metadata(&id, &content);
                let enabled = !disabled.contains(&id);
                out.push(SkillEntry {
                    id,
                    name,
                    description,
                    path: md_path.to_string_lossy().to_string(),
                    is_dir: true,
                    enabled,
                    size_bytes,
                    source: None,
                    source_label: None,
                });
            } else if depth < MAX_SKILL_SCAN_DEPTH {
                // Category or grouping folder (e.g., Hermes' `skills/software-development/github/SKILL.md`).
                // Do not recurse into skill directories themselves so `references/`, `scripts/`, etc. are ignored.
                prefix.push(file_name);
                scan_skills_recursive(&path, depth + 1, prefix, disabled, seen_ids, out);
                prefix.pop();
            }
        } else if depth == 0
            && path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let id = stem.to_string();
                if !seen_ids.insert(id.clone()) {
                    continue;
                }
                let content = fs::read_to_string(&path).unwrap_or_default();
                let size_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let (name, description) = parse_skill_metadata(&id, &content);
                let enabled = !disabled.contains(&id);
                out.push(SkillEntry {
                    id,
                    name,
                    description,
                    path: path.to_string_lossy().to_string(),
                    is_dir: false,
                    enabled,
                    size_bytes,
                    source: None,
                    source_label: None,
                });
            }
        }
    }
}

/// Normalized backend identity key used to deduplicate identical MCP servers
/// imported across multiple harnesses (e.g. `blender` in both `opencode` and `antigravity`).
pub(crate) fn mcp_backend_key(srv: &LocalMcpServer) -> String {
    match srv.transport {
        McpTransport::Stdio => {
            let cmd = srv.command.trim().replace('\\', "/").to_ascii_lowercase();
            let args: Vec<String> = srv
                .args
                .iter()
                .map(|a| a.trim().replace('\\', "/"))
                .collect();
            serde_json::to_string(&("stdio", cmd, args)).unwrap_or_default()
        }
        McpTransport::Http => {
            let url = srv
                .url
                .as_deref()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/')
                .to_ascii_lowercase();
            format!("http:{url}")
        }
    }
}

/// Merge manual servers with discovered imported servers, deduplicating by `id`
/// and by normalized backend key (manual servers always win).
pub(crate) fn merge_effective_mcp_servers(
    cfg: &ToolsHubConfig,
    imported_batches: Vec<Vec<LocalMcpServer>>,
) -> Vec<LocalMcpServer> {
    let mut out: Vec<LocalMcpServer> = cfg
        .mcp_servers
        .iter()
        .cloned()
        .map(|mut s| {
            if let Some(&mode) = cfg.mcp_expose_modes.get(&s.id) {
                s.expose_mode = mode;
            }
            s
        })
        .collect();
    let mut seen_ids: BTreeSet<String> = out.iter().map(|s| s.id.clone()).collect();
    let mut seen_backends: BTreeSet<String> = out.iter().map(mcp_backend_key).collect();

    for batch in imported_batches {
        for mut srv in batch {
            if !seen_ids.insert(srv.id.clone()) {
                continue;
            }
            let backend = mcp_backend_key(&srv);
            if !backend.is_empty() && !seen_backends.insert(backend) {
                continue;
            }
            srv.enabled = !cfg.disabled_mcps.contains(&srv.id);
            srv.expose_mode = cfg
                .mcp_expose_modes
                .get(&srv.id)
                .copied()
                .unwrap_or(McpExposeMode::OnDemand);
            srv.api_key = cfg
                .imported_mcp_api_keys
                .get(&srv.id)
                .cloned()
                .unwrap_or_default();
            out.push(srv);
        }
    }
    out
}

/// Resolve all effective MCP servers: user-configured native servers plus
/// dynamically imported servers from harnesses enabled in `cfg.imported_harnesses`.
pub fn effective_mcp_servers(cfg: &ToolsHubConfig) -> Vec<LocalMcpServer> {
    if cfg.imported_harnesses.is_empty() {
        return merge_effective_mcp_servers(cfg, Vec::new());
    }
    let batches: Vec<Vec<LocalMcpServer>> = crate::harness_import::discover_all_harnesses()
        .into_iter()
        .filter(|h| cfg.imported_harnesses.contains(&h.id))
        .map(|h| h.mcp_servers)
        .collect();
    merge_effective_mcp_servers(cfg, batches)
}

/// Resolve all effective skills: skills in RHM's configured skills directory
/// plus dynamically imported skills from harnesses enabled in `cfg.imported_harnesses`.
pub fn effective_skills(cfg: &ToolsHubConfig) -> Vec<SkillEntry> {
    let eff_dir = effective_skills_dir(cfg);
    let mut out = scan_skills_in_dir(&eff_dir, &cfg.disabled_skills);
    if cfg.imported_harnesses.is_empty() {
        return out;
    }
    let mut seen: BTreeSet<String> = out.iter().map(|s| s.id.clone()).collect();
    for h in crate::harness_import::discover_all_harnesses() {
        if !cfg.imported_harnesses.contains(&h.id) {
            continue;
        }
        let label = crate::harness_import::harness_display_name(&h.id).to_string();
        for mut sk in h.skills {
            if !seen.insert(sk.id.clone()) {
                continue;
            }
            sk.enabled = !cfg.disabled_skills.contains(&sk.id);
            sk.source_label = Some(label.clone());
            out.push(sk);
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// Build UI/API summaries for all 6 supported harnesses (installed ones first).
pub fn build_harness_import_summaries(
    cfg: &ToolsHubConfig,
) -> Vec<crate::harness_import::HarnessImportSummary> {
    use crate::harness_import::{
        discover_all_harnesses, HarnessImportSummary, HarnessMcpPreview, HarnessSkillPreview,
    };

    let mut list: Vec<HarnessImportSummary> = discover_all_harnesses()
        .into_iter()
        .map(|h| {
            let import_enabled = cfg.imported_harnesses.contains(&h.id);
            let mcp_servers: Vec<HarnessMcpPreview> = h
                .mcp_servers
                .iter()
                .map(|s| {
                    let detail = match s.transport {
                        McpTransport::Http => s.url.clone().unwrap_or_default(),
                        McpTransport::Stdio => {
                            if s.args.is_empty() {
                                s.command.clone()
                            } else {
                                format!("{} {}", s.command, s.args.join(" "))
                            }
                        }
                    };
                    HarnessMcpPreview {
                        id: s.id.clone(),
                        name: s.name.clone(),
                        transport: s.transport,
                        detail,
                        enabled: !cfg.disabled_mcps.contains(&s.id),
                    }
                })
                .collect();
            let skills: Vec<HarnessSkillPreview> = h
                .skills
                .iter()
                .map(|s| HarnessSkillPreview {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    description: s.description.clone(),
                    enabled: !cfg.disabled_skills.contains(&s.id),
                })
                .collect();
            HarnessImportSummary {
                id: h.id,
                name: h.name,
                installed: h.installed,
                import_enabled,
                config_paths: h.config_paths,
                skills_dirs: h.skills_dirs,
                mcp_count: mcp_servers.len(),
                skill_count: skills.len(),
                mcp_servers,
                skills,
            }
        })
        .collect();

    // Sort installed harnesses first, then by total discovered items descending.
    list.sort_by(|a, b| {
        b.installed
            .cmp(&a.installed)
            .then_with(|| (b.mcp_count + b.skill_count).cmp(&(a.mcp_count + a.skill_count)))
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

/// Enable or disable 1-click import from a supported external harness.
pub fn set_harness_import_enabled_in(
    path: &Path,
    harness_id: &str,
    enabled: bool,
) -> Result<crate::harness_import::HarnessImportSummary, String> {
    let norm = crate::harness_import::normalize_harness_id(harness_id)
        .ok_or_else(|| format!("unknown harness '{harness_id}'; expected one of opencode, codex, antigravity, claude_code, dsh, hermes"))?;
    let mut cfg = load_config_from(path);
    if enabled {
        cfg.imported_harnesses.insert(norm.to_string());
        // Mint stable per-endpoint API keys for any discovered MCPs in this harness.
        for h in crate::harness_import::discover_all_harnesses() {
            if h.id == norm {
                for srv in h.mcp_servers {
                    cfg.imported_mcp_api_keys
                        .entry(srv.id)
                        .or_insert_with(generate_mcp_api_key);
                }
            }
        }
    } else {
        cfg.imported_harnesses.remove(norm);
    }
    save_config_to(path, &cfg)?;
    let summary = build_harness_import_summaries(&cfg)
        .into_iter()
        .find(|s| s.id == norm)
        .ok_or_else(|| format!("harness '{norm}' summary unavailable"))?;
    Ok(summary)
}

pub fn set_harness_import_enabled(
    harness_id: &str,
    enabled: bool,
) -> Result<crate::harness_import::HarnessImportSummary, String> {
    set_harness_import_enabled_in(&default_tools_hub_config_path(), harness_id, enabled)
}

pub fn build_snapshot(
    cfg: &ToolsHubConfig,
    base_url: Option<&str>,
    running_ids: &BTreeSet<String>,
    errors: &BTreeMap<String, String>,
) -> ToolsHubSnapshot {
    let default_dir = default_skills_dir();
    let eff_dir = effective_skills_dir(cfg);
    let is_default_skills_dir = cfg
        .skills_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none();
    let skills_dir_exists = eff_dir.is_dir();
    let skills = effective_skills(cfg);
    let enabled_skill_count = skills.iter().filter(|s| s.enabled).count();

    let clean_base = base_url
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    let effective_mcps = effective_mcp_servers(cfg);
    let mut mcp_servers = Vec::with_capacity(effective_mcps.len());
    let mut enabled_mcp_count = 0usize;
    for srv in &effective_mcps {
        if srv.enabled {
            enabled_mcp_count += 1;
        }
        let endpoint_path = format!("/mcp/{}", srv.id);
        let endpoint_url = match &clean_base {
            Some(base) => format!("{base}{endpoint_path}"),
            None => endpoint_path.clone(),
        };
        let last_error = errors.get(&srv.id).cloned();
        let status = if !srv.enabled {
            "disabled".to_string()
        } else if last_error.is_some() {
            "error".to_string()
        } else if running_ids.contains(&srv.id) {
            "running".to_string()
        } else {
            "idle".to_string()
        };
        let source_label = srv
            .source
            .as_deref()
            .map(|id| crate::harness_import::harness_display_name(id).to_string());
        mcp_servers.push(McpServerSnapshot {
            id: srv.id.clone(),
            name: srv.name.clone(),
            transport: srv.transport,
            enabled: srv.enabled,
            expose_mode: srv.expose_mode,
            command: srv.command.clone(),
            args: srv.args.clone(),
            env: srv.env.clone(),
            cwd: srv.cwd.clone(),
            url: srv.url.clone(),
            headers: srv.headers.clone(),
            api_key: srv.api_key.clone(),
            endpoint_url,
            endpoint_path,
            status,
            last_error,
            source: srv.source.clone(),
            source_label,
        });
    }

    let harness_imports = build_harness_import_summaries(cfg);

    ToolsHubSnapshot {
        skills_dir: eff_dir.to_string_lossy().to_string(),
        default_skills_dir: default_dir.to_string_lossy().to_string(),
        is_default_skills_dir,
        skills_dir_exists,
        skills,
        mcp_servers,
        enabled_mcp_count,
        enabled_skill_count,
        harness_imports,
    }
}

/// Generate a cryptographically random per-endpoint API key (`rhm_mcp_<64 hex chars>`).
pub fn generate_mcp_api_key() -> String {
    format!(
        "rhm_mcp_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify whether `candidate` matches the dedicated `api_key` of enabled local MCP server `slug`.
pub fn verify_mcp_api_key(slug: &str, candidate: &str) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return false;
    }
    let cfg = load_config();
    let effective = effective_mcp_servers(&cfg);
    let Some(srv) = effective.iter().find(|s| s.id == slug) else {
        return false;
    };
    if !srv.enabled || srv.api_key.trim().is_empty() {
        return false;
    }
    constant_time_eq(srv.api_key.as_bytes(), cand.as_bytes())
}

pub fn regenerate_mcp_api_key_in(path: &Path, id: &str) -> Result<LocalMcpServer, String> {
    let mut cfg = load_config_from(path);
    if let Some(srv) = cfg.mcp_servers.iter_mut().find(|s| s.id == id) {
        srv.api_key = generate_mcp_api_key();
        let updated = srv.clone();
        save_config_to(path, &cfg)?;
        return Ok(updated);
    }
    // Support regenerating the standalone API key for an imported harness MCP.
    let mut imported = effective_mcp_servers(&cfg)
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("MCP server '{id}' not found"))?;
    let new_key = generate_mcp_api_key();
    cfg.imported_mcp_api_keys
        .insert(id.to_string(), new_key.clone());
    imported.api_key = new_key;
    save_config_to(path, &cfg)?;
    Ok(imported)
}

pub fn regenerate_mcp_api_key(id: &str) -> Result<LocalMcpServer, String> {
    regenerate_mcp_api_key_in(&default_tools_hub_config_path(), id)
}

/// Auto-detect a local MCP server configuration from a cloned project folder.
///
/// Inspection order:
/// 1. `.mcp.json` or `mcp.json` (`mcpServers` / `servers`)
/// 2. `pyproject.toml` (`[project.scripts]` or `[project].name` -> `uv --directory <dir> run <entry>`)
/// 3. `package.json` (`bin` / `main` / `build/index.js` / `dist/index.js` -> `node <entry>`)
/// 4. `Cargo.toml` (`[package].name` -> `cargo run --release --manifest-path <dir>/Cargo.toml`)
/// 5. Fallback: `server.py` / `main.py` (`python`) or `index.js` (`node`)
pub fn detect_mcp_from_folder(dir: &Path) -> Result<LocalMcpServer, String> {
    if !dir.is_dir() {
        return Err(format!("not a directory: {}", dir.display()));
    }
    let abs_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    // Strip Windows extended-length prefix `\\?\` for clean CLI arguments
    let dir_str = {
        let raw = abs_dir.to_string_lossy().to_string();
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    };
    let folder_name = abs_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mcp-server")
        .to_string();

    // 1. .mcp.json or mcp.json
    for cfg_name in [".mcp.json", "mcp.json"] {
        let p = abs_dir.join(cfg_name);
        if p.is_file() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let map = val
                        .get("mcpServers")
                        .or_else(|| val.get("servers"))
                        .and_then(Value::as_object);
                    if let Some(servers) = map {
                        if let Some((key, entry)) = servers.iter().next() {
                            if let Some(cmd) = entry.get("command").and_then(Value::as_str) {
                                let args = entry
                                    .get("args")
                                    .and_then(Value::as_array)
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|v| v.as_str().map(str::to_string))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let env = entry
                                    .get("env")
                                    .and_then(Value::as_object)
                                    .map(|o| {
                                        o.iter()
                                            .filter_map(|(k, v)| {
                                                v.as_str().map(|s| (k.clone(), s.to_string()))
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                return Ok(LocalMcpServer {
                                    id: sanitize_slug(key),
                                    name: key.clone(),
                                    transport: McpTransport::Stdio,
                                    enabled: true,
                                    expose_mode: McpExposeMode::default(),
                                    command: cmd.to_string(),
                                    args,
                                    env,
                                    cwd: Some(dir_str),
                                    url: None,
                                    headers: BTreeMap::new(),
                                    api_key: String::new(),
                                    source: None,
                                });
                            } else if let Some(url) = entry.get("url").and_then(Value::as_str) {
                                return Ok(LocalMcpServer {
                                    id: sanitize_slug(key),
                                    name: key.clone(),
                                    transport: McpTransport::Http,
                                    enabled: true,
                                    expose_mode: McpExposeMode::default(),
                                    command: String::new(),
                                    args: Vec::new(),
                                    env: BTreeMap::new(),
                                    cwd: None,
                                    url: Some(url.to_string()),
                                    headers: BTreeMap::new(),
                                    api_key: String::new(),
                                    source: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. pyproject.toml (uv / Python MCP)
    let pyproject = abs_dir.join("pyproject.toml");
    if pyproject.is_file() {
        if let Ok(raw) = fs::read_to_string(&pyproject) {
            if let Ok(doc) = toml::from_str::<toml::Value>(&raw) {
                let proj_name = doc
                    .get("project")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&folder_name)
                    .to_string();
                let script_entry = doc
                    .get("project")
                    .and_then(|p| p.get("scripts"))
                    .and_then(|s| s.as_table())
                    .and_then(|t| t.keys().next())
                    .cloned();
                let run_target = script_entry.unwrap_or_else(|| {
                    if abs_dir.join("main.py").is_file() {
                        "main.py".to_string()
                    } else if abs_dir.join("server.py").is_file() {
                        "server.py".to_string()
                    } else {
                        proj_name.clone()
                    }
                });
                return Ok(LocalMcpServer {
                    id: sanitize_slug(&proj_name),
                    name: proj_name,
                    transport: McpTransport::Stdio,
                    enabled: true,
                    expose_mode: McpExposeMode::default(),
                    command: "uv".to_string(),
                    args: vec![
                        "--directory".to_string(),
                        dir_str.clone(),
                        "run".to_string(),
                        run_target,
                    ],
                    env: BTreeMap::new(),
                    cwd: Some(dir_str),
                    url: None,
                    headers: BTreeMap::new(),
                    api_key: String::new(),
                    source: None,
                });
            }
        }
    }

    // 3. package.json (Node / TypeScript MCP)
    let pkg_json = abs_dir.join("package.json");
    if pkg_json.is_file() {
        if let Ok(raw) = fs::read_to_string(&pkg_json) {
            if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
                let pkg_name = doc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&folder_name)
                    .to_string();
                let display_name = pkg_name.rsplit('/').next().unwrap_or(&pkg_name).to_string();
                let entry_rel = doc
                    .get("bin")
                    .and_then(|b| match b {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(m) => m
                            .values()
                            .next()
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        _ => None,
                    })
                    .or_else(|| doc.get("main").and_then(Value::as_str).map(str::to_string))
                    .or_else(|| {
                        ["build/index.js", "dist/index.js", "index.js"]
                            .iter()
                            .find(|rel| abs_dir.join(rel).is_file())
                            .map(|s| (*s).to_string())
                    });
                if let Some(rel) = entry_rel {
                    let full_entry = abs_dir.join(&rel);
                    let entry_str = full_entry
                        .to_string_lossy()
                        .strip_prefix(r"\\?\")
                        .unwrap_or(&full_entry.to_string_lossy())
                        .to_string();
                    return Ok(LocalMcpServer {
                        id: sanitize_slug(&display_name),
                        name: display_name,
                        transport: McpTransport::Stdio,
                        enabled: true,
                        expose_mode: McpExposeMode::default(),
                        command: "node".to_string(),
                        args: vec![entry_str],
                        env: BTreeMap::new(),
                        cwd: Some(dir_str),
                        url: None,
                        headers: BTreeMap::new(),
                        api_key: String::new(),
                        source: None,
                    });
                }
            }
        }
    }

    // 4. Cargo.toml (Rust MCP)
    let cargo_toml = abs_dir.join("Cargo.toml");
    if cargo_toml.is_file() {
        if let Ok(raw) = fs::read_to_string(&cargo_toml) {
            if let Ok(doc) = toml::from_str::<toml::Value>(&raw) {
                let pkg_name = doc
                    .get("package")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&folder_name)
                    .to_string();
                return Ok(LocalMcpServer {
                    id: sanitize_slug(&pkg_name),
                    name: pkg_name,
                    transport: McpTransport::Stdio,
                    enabled: true,
                    expose_mode: McpExposeMode::default(),
                    command: "cargo".to_string(),
                    args: vec![
                        "run".to_string(),
                        "--release".to_string(),
                        "--quiet".to_string(),
                        "--manifest-path".to_string(),
                        cargo_toml
                            .to_string_lossy()
                            .strip_prefix(r"\\?\")
                            .unwrap_or(&cargo_toml.to_string_lossy())
                            .to_string(),
                    ],
                    env: BTreeMap::new(),
                    cwd: Some(dir_str),
                    url: None,
                    headers: BTreeMap::new(),
                    api_key: String::new(),
                    source: None,
                });
            }
        }
    }

    // 5. Simple script fallback
    for py_file in ["server.py", "main.py", "app.py"] {
        let p = abs_dir.join(py_file);
        if p.is_file() {
            return Ok(LocalMcpServer {
                id: sanitize_slug(&folder_name),
                name: folder_name,
                transport: McpTransport::Stdio,
                enabled: true,
                expose_mode: McpExposeMode::default(),
                command: "python".to_string(),
                args: vec![p
                    .to_string_lossy()
                    .strip_prefix(r"\\?\")
                    .unwrap_or(&p.to_string_lossy())
                    .to_string()],
                env: BTreeMap::new(),
                cwd: Some(dir_str),
                url: None,
                headers: BTreeMap::new(),
                api_key: String::new(),
                source: None,
            });
        }
    }
    let idx_js = abs_dir.join("index.js");
    if idx_js.is_file() {
        return Ok(LocalMcpServer {
            id: sanitize_slug(&folder_name),
            name: folder_name,
            transport: McpTransport::Stdio,
            enabled: true,
            expose_mode: McpExposeMode::default(),
            command: "node".to_string(),
            args: vec![idx_js
                .to_string_lossy()
                .strip_prefix(r"\\?\")
                .unwrap_or(&idx_js.to_string_lossy())
                .to_string()],
            env: BTreeMap::new(),
            cwd: Some(dir_str),
            url: None,
            headers: BTreeMap::new(),
            api_key: String::new(),
            source: None,
        });
    }

    Err(format!(
        "Could not auto-detect MCP entrypoint in {} (checked .mcp.json, pyproject.toml, package.json, Cargo.toml, server.py/main.py, index.js)",
        dir_str
    ))
}

pub fn upsert_mcp_server_in(
    path: &Path,
    mut server: LocalMcpServer,
) -> Result<LocalMcpServer, String> {
    validate_mcp_server(&mut server)?;
    let mut cfg = load_config_from(path);
    if let Some(existing) = cfg.mcp_servers.iter_mut().find(|s| s.id == server.id) {
        if server.api_key.trim().is_empty() {
            server.api_key = if existing.api_key.trim().is_empty() {
                generate_mcp_api_key()
            } else {
                existing.api_key.clone()
            };
        }
        *existing = server.clone();
    } else {
        if server.api_key.trim().is_empty() {
            server.api_key = generate_mcp_api_key();
        }
        cfg.mcp_servers.push(server.clone());
    }
    save_config_to(path, &cfg)?;
    Ok(server)
}

pub fn set_mcp_enabled_in(path: &Path, id: &str, enabled: bool) -> Result<LocalMcpServer, String> {
    let mut cfg = load_config_from(path);
    if let Some(srv) = cfg.mcp_servers.iter_mut().find(|s| s.id == id) {
        srv.enabled = enabled;
        let updated = srv.clone();
        save_config_to(path, &cfg)?;
        return Ok(updated);
    }
    // Check imported harness MCP servers so each can be toggled individually.
    let mut imported = effective_mcp_servers(&cfg)
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("MCP server '{id}' not found"))?;
    if enabled {
        cfg.disabled_mcps.remove(id);
    } else {
        cfg.disabled_mcps.insert(id.to_string());
    }
    imported.enabled = enabled;
    save_config_to(path, &cfg)?;
    Ok(imported)
}

pub fn set_mcp_expose_mode_in(
    path: &Path,
    id: &str,
    expose_mode: McpExposeMode,
) -> Result<LocalMcpServer, String> {
    let mut cfg = load_config_from(path);
    if let Some(srv) = cfg.mcp_servers.iter_mut().find(|s| s.id == id) {
        srv.expose_mode = expose_mode;
        cfg.mcp_expose_modes.remove(id);
        let updated = srv.clone();
        save_config_to(path, &cfg)?;
        return Ok(updated);
    }
    let mut imported = effective_mcp_servers(&cfg)
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("MCP server '{id}' not found"))?;
    cfg.mcp_expose_modes.insert(id.to_string(), expose_mode);
    imported.expose_mode = expose_mode;
    save_config_to(path, &cfg)?;
    Ok(imported)
}

pub fn delete_mcp_server_in(path: &Path, id: &str) -> Result<(), String> {
    let mut cfg = load_config_from(path);
    let before = cfg.mcp_servers.len();
    cfg.mcp_servers.retain(|s| s.id != id);
    if cfg.mcp_servers.len() == before {
        return Err(format!("MCP server '{id}' not found"));
    }
    save_config_to(path, &cfg)
}

pub fn set_skills_dir_in(path: &Path, dir: Option<String>) -> Result<PathBuf, String> {
    let mut cfg = load_config_from(path);
    let cleaned = dir.and_then(|s| {
        let t = s.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    });
    if let Some(ref custom) = cleaned {
        let p = PathBuf::from(custom);
        if !p.exists() {
            fs::create_dir_all(&p)
                .map_err(|e| format!("failed to create skills dir {}: {e}", p.display()))?;
        } else if !p.is_dir() {
            return Err(format!("path is not a directory: {}", p.display()));
        }
    }
    cfg.skills_dir = cleaned;
    let eff = effective_skills_dir(&cfg);
    save_config_to(path, &cfg)?;
    Ok(eff)
}

pub fn set_skill_enabled_in(path: &Path, id: &str, enabled: bool) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err("invalid skill id".to_string());
    }
    let mut cfg = load_config_from(path);
    if enabled {
        cfg.disabled_skills.remove(id);
    } else {
        cfg.disabled_skills.insert(id.to_string());
    }
    save_config_to(path, &cfg)
}

pub fn delete_skill_in(path: &Path, id: &str) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err("invalid skill id".to_string());
    }
    let mut cfg = load_config_from(path);
    let eff = effective_skills_dir(&cfg);
    let eff_canon = fs::canonicalize(&eff)
        .map_err(|e| format!("skills dir not accessible ({}): {e}", eff.display()))?;

    let dir_candidate = eff.join(id);
    let file_candidate = eff.join(format!("{id}.md"));

    if dir_candidate.is_dir() {
        let canon = fs::canonicalize(&dir_candidate)
            .map_err(|e| format!("failed to resolve skill dir: {e}"))?;
        if !canon.starts_with(&eff_canon) || canon == eff_canon {
            return Err("refusing to delete path outside skills directory".to_string());
        }
        fs::remove_dir_all(&canon)
            .map_err(|e| format!("failed to delete skill folder '{}': {e}", id))?;
    } else if file_candidate.is_file() {
        let canon = fs::canonicalize(&file_candidate)
            .map_err(|e| format!("failed to resolve skill file: {e}"))?;
        if !canon.starts_with(&eff_canon) {
            return Err("refusing to delete path outside skills directory".to_string());
        }
        fs::remove_file(&canon)
            .map_err(|e| format!("failed to delete skill file '{}': {e}", id))?;
    } else {
        return Err(format!("skill '{id}' not found in {}", eff.display()));
    }

    cfg.disabled_skills.remove(id);
    save_config_to(path, &cfg)
}

/// Convenience wrappers using the default config path.
pub fn upsert_mcp_server(server: LocalMcpServer) -> Result<LocalMcpServer, String> {
    upsert_mcp_server_in(&default_tools_hub_config_path(), server)
}
pub fn set_mcp_enabled(id: &str, enabled: bool) -> Result<LocalMcpServer, String> {
    set_mcp_enabled_in(&default_tools_hub_config_path(), id, enabled)
}
pub fn set_mcp_expose_mode(id: &str, expose_mode: McpExposeMode) -> Result<LocalMcpServer, String> {
    set_mcp_expose_mode_in(&default_tools_hub_config_path(), id, expose_mode)
}
pub fn delete_mcp_server(id: &str) -> Result<(), String> {
    delete_mcp_server_in(&default_tools_hub_config_path(), id)
}
pub fn set_skills_dir(dir: Option<String>) -> Result<PathBuf, String> {
    set_skills_dir_in(&default_tools_hub_config_path(), dir)
}
pub fn set_skill_enabled(id: &str, enabled: bool) -> Result<(), String> {
    set_skill_enabled_in(&default_tools_hub_config_path(), id, enabled)
}
pub fn delete_skill(id: &str) -> Result<(), String> {
    delete_skill_in(&default_tools_hub_config_path(), id)
}

/// MCP tool `list_skills`: list enabled skills from the configured skills folder
/// and any enabled harness imports.
pub fn tool_list_skills() -> Result<Value, String> {
    let cfg = load_config();
    let eff = effective_skills_dir(&cfg);
    let skills: Vec<Value> = effective_skills(&cfg)
        .into_iter()
        .filter(|s| s.enabled)
        .map(|s| {
            json!({
                "id": s.id,
                "name": s.name,
                "description": s.description,
                "is_dir": s.is_dir,
                "size_bytes": s.size_bytes,
                "source": s.source,
            })
        })
        .collect();
    Ok(json!({
        "skills_dir": eff.to_string_lossy(),
        "count": skills.len(),
        "skills": skills,
    }))
}

/// MCP tool `read_skill`: read the full Markdown content of an enabled skill by `id` or `name`.
pub fn tool_read_skill(args: &Value) -> Result<Value, String> {
    let query = args
        .get("name")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required parameter 'name'".to_string())?;

    let cfg = load_config();
    let skills = effective_skills(&cfg);
    let found = skills
        .into_iter()
        .find(|s| s.id.eq_ignore_ascii_case(query) || s.name.eq_ignore_ascii_case(query))
        .ok_or_else(|| format!("skill '{query}' not found"))?;
    if !found.enabled {
        return Err(format!("skill '{}' is currently disabled", found.id));
    }
    let content = fs::read_to_string(&found.path)
        .map_err(|e| format!("failed to read skill '{}': {e}", found.id))?;
    Ok(json!({
        "id": found.id,
        "name": found.name,
        "description": found.description,
        "path": found.path,
        "source": found.source,
        "content": content,
    }))
}

use crate::protocol::ToolDefinition;

/// Build concise MCP `initialize.instructions` describing enabled local skills
/// and enabled local MCP servers configured on this host so AI clients can use
/// them natively when calling this node.
pub fn build_tools_hub_instructions() -> Option<String> {
    let cfg = load_config();
    build_tools_hub_instructions_for(&cfg)
}

pub fn build_tools_hub_instructions_for(cfg: &ToolsHubConfig) -> Option<String> {
    let enabled_skills: Vec<SkillEntry> = effective_skills(cfg)
        .into_iter()
        .filter(|s| s.enabled)
        .collect();
    let effective_mcps = effective_mcp_servers(cfg);
    let enabled_mcps: Vec<&LocalMcpServer> = effective_mcps.iter().filter(|s| s.enabled).collect();

    if enabled_skills.is_empty() && enabled_mcps.is_empty() {
        return None;
    }

    let mut lines = Vec::new();
    if !enabled_skills.is_empty() {
        lines.push(format!(
            "Connected local skills on this host ({}): call `read_skill(name=...)` when a task matches a skill.",
            enabled_skills.len()
        ));
        for sk in &enabled_skills {
            if sk.description.trim().is_empty() {
                lines.push(format!("- skill `{}` ({})", sk.id, sk.name));
            } else {
                let desc: String = sk.description.chars().take(160).collect();
                lines.push(format!("- skill `{}` ({}): {}", sk.id, sk.name, desc));
            }
        }
    }
    if !enabled_mcps.is_empty() {
        lines.push(format!(
            "Connected local MCP servers on this host ({}): `on_demand` servers (default) are inspected/invoked via `list_mcp_tools` + `call_mcp_tool`; `inline` servers are also exposed natively in `tools/list` as `mcp_<slug>__<tool>`.",
            enabled_mcps.len()
        ));
        for srv in &enabled_mcps {
            let transport = match srv.transport {
                McpTransport::Stdio => "stdio",
                McpTransport::Http => "http",
            };
            let slug_ns = srv.id.replace('-', "_");
            match srv.expose_mode {
                McpExposeMode::OnDemand => {
                    lines.push(format!(
                        "- mcp `{}` ({}, {}, on_demand) -> use `list_mcp_tools` / `call_mcp_tool`",
                        srv.id, srv.name, transport
                    ));
                }
                McpExposeMode::Inline => {
                    lines.push(format!(
                        "- mcp `{}` ({}, {}, inline, tool prefix `mcp_{}__`)",
                        srv.id, srv.name, transport, slug_ns
                    ));
                }
            }
        }
    }

    Some(lines.join("\n"))
}

/// Default directory where MCP servers installed from git URLs are cloned.
pub fn default_mcp_servers_dir() -> PathBuf {
    default_config_dir().join("mcp-servers")
}

/// Convert a GitHub `blob` URL into a `raw.githubusercontent.com` URL so single
/// Markdown skill files can be fetched directly.
pub fn normalize_github_raw_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
    {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() >= 5 && parts[2] == "blob" {
            let owner = parts[0];
            let repo = parts[1];
            let branch = parts[3];
            let path = parts[4..].join("/");
            return format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{path}");
        }
    }
    trimmed.to_string()
}

/// Write or update a local skill `<slug>/SKILL.md` inside the configured skills
/// directory and enable it.
pub fn install_skill_content_in(
    config_path: &Path,
    id_or_name: &str,
    content: &str,
) -> Result<SkillEntry, String> {
    let slug = sanitize_slug(id_or_name);
    if slug.is_empty() {
        return Err("skill name/id must contain at least one alphanumeric character".to_string());
    }
    if content.trim().is_empty() {
        return Err("skill content cannot be empty".to_string());
    }

    let mut cfg = load_config_from(config_path);
    let eff = effective_skills_dir(&cfg);
    fs::create_dir_all(&eff)
        .map_err(|e| format!("failed to create skills dir {}: {e}", eff.display()))?;
    let eff_canon = fs::canonicalize(&eff)
        .map_err(|e| format!("skills dir not accessible ({}): {e}", eff.display()))?;

    let target_dir = eff.join(&slug);
    fs::create_dir_all(&target_dir)
        .map_err(|e| format!("failed to create skill dir {}: {e}", target_dir.display()))?;
    let target_canon =
        fs::canonicalize(&target_dir).map_err(|e| format!("failed to resolve skill dir: {e}"))?;
    if !target_canon.starts_with(&eff_canon) || target_canon == eff_canon {
        return Err("refusing to write skill outside skills directory".to_string());
    }

    let skill_file = target_canon.join("SKILL.md");
    fs::write(&skill_file, content)
        .map_err(|e| format!("failed to write {}: {e}", skill_file.display()))?;

    cfg.disabled_skills.remove(&slug);
    save_config_to(config_path, &cfg)?;

    let skills = scan_skills_in_dir(&eff, &cfg.disabled_skills);
    skills
        .into_iter()
        .find(|s| s.id == slug)
        .ok_or_else(|| format!("installed skill '{slug}' could not be scanned"))
}

pub fn install_skill_content(id_or_name: &str, content: &str) -> Result<SkillEntry, String> {
    install_skill_content_in(&default_tools_hub_config_path(), id_or_name, content)
}

/// MCP tool definitions exposing enabled local skills and skill management.
pub fn skills_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "list_skills",
            description: "List enabled local skills from the configured RHM skills directory.",
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolDefinition {
            name: "read_skill",
            description: "Read the full Markdown instructions of an enabled local skill by name or id.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Skill id or name as returned by list_skills"
                    }
                },
                "required": ["name"]
            }),
        },
        ToolDefinition {
            name: "manage_skills",
            description: "Install, list, enable/disable, or delete local skills on this host via MCP API. Supports installing from a URL (direct Markdown or GitHub file/repo link), raw Markdown content, or a local file/folder path, and makes the skill immediately available.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "install", "toggle", "delete"],
                        "description": "Operation to perform on local skills"
                    },
                    "id": {
                        "type": "string",
                        "description": "Skill slug/id (required for toggle/delete; optional override for install)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Display name or slug for install when installing from content or URL"
                    },
                    "url": {
                        "type": "string",
                        "description": "HTTP(S) URL to a SKILL.md/.md file or GitHub repository/file link (for action='install')"
                    },
                    "content": {
                        "type": "string",
                        "description": "Raw Markdown content of SKILL.md (for action='install')"
                    },
                    "source_path": {
                        "type": "string",
                        "description": "Local path to an existing skill folder or .md file to copy into the skills directory (for action='install')"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Target enabled state (for action='toggle')"
                    }
                },
                "required": ["action"]
            }),
        },
    ]
}

/// MCP tool definitions for inspecting, invoking, and installing connected local MCP servers natively.
pub fn local_mcp_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "list_local_mcps",
            description: "List enabled local MCP servers connected to this host (id, name, transport, expose_mode, status, standalone endpoint path).",
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        },
        ToolDefinition {
            name: "list_mcp_tools",
            description: "List tools from a connected local MCP server. In default `detail='auto'` mode, servers with <= 15 tools and <= 24 KiB of schemas return full schemas immediately; larger servers return a complete 1-line compact catalog of ALL tools (name, params with `*` for required, summary). Pass `tools=['tool_a', ...]` (up to 20) to fetch full input schemas for selected tools.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Local MCP server slug/id as returned by list_local_mcps"
                    },
                    "detail": {
                        "type": "string",
                        "enum": ["auto", "compact", "full"],
                        "default": "auto",
                        "description": "Detail level: 'auto' (full if <= 15 tools and <= 24 KiB, else compact), 'compact' (all tools as name + params + 1-line summary), or 'full' (complete JSON schemas). Ignored when `tools` is supplied."
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 20,
                        "description": "Optional list of exact tool names (max 20) to fetch full descriptions and inputSchemas for."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Bypass cached tool catalog and re-query the upstream MCP server."
                    }
                },
                "required": ["server"]
            }),
        },
        ToolDefinition {
            name: "call_mcp_tool",
            description: "Invoke a tool on a connected local MCP server natively through this host. Pass the server's own tool name (without `mcp_<slug>__` prefix); returns `did_you_mean` on unknown tool names and attaches `inputSchema` if required arguments are missing.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Local MCP server slug/id as returned by list_local_mcps"
                    },
                    "tool": {
                        "type": "string",
                        "description": "Tool name on that local MCP server (without `mcp_<slug>__` prefix)"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments object to pass to the local MCP tool"
                    }
                },
                "required": ["server", "tool"]
            }),
        },
        ToolDefinition {
            name: "manage_local_mcp",
            description: "Install, register, enable/disable, configure expose_mode ('on_demand' default or 'inline'), list, or delete local MCP servers on this host via MCP API. Supports cloning a Git/GitHub repo URL (auto-detecting launch command and installing dependencies), registering a local folder, configuring a stdio command (e.g. npx/uvx), or connecting an HTTP/SSE MCP URL.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "install", "upsert", "toggle", "delete"],
                        "description": "Operation to perform on local MCP servers"
                    },
                    "id": {
                        "type": "string",
                        "description": "Server slug/id (required for toggle/delete; optional override for install/upsert)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Human-readable server name"
                    },
                    "repo_url": {
                        "type": "string",
                        "description": "Git/GitHub repository URL to clone and auto-configure (for action='install')"
                    },
                    "subdir": {
                        "type": "string",
                        "description": "Optional subdirectory inside the cloned repo containing the MCP server"
                    },
                    "install_deps": {
                        "type": "boolean",
                        "description": "When cloning repo_url, run npm install / uv sync / pip install automatically (default: true)"
                    },
                    "folder": {
                        "type": "string",
                        "description": "Existing local folder path to auto-detect and register as a stdio MCP server"
                    },
                    "transport": {
                        "type": "string",
                        "enum": ["stdio", "http"],
                        "description": "Transport type (auto-inferred from url vs command/folder/repo_url if omitted)"
                    },
                    "command": {
                        "type": "string",
                        "description": "Executable command for stdio transport (e.g. 'npx', 'uvx', 'node', 'python')"
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Command-line arguments for stdio transport"
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Environment variables for stdio transport"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory for stdio transport"
                    },
                    "url": {
                        "type": "string",
                        "description": "HTTP/SSE endpoint URL for http transport"
                    },
                    "headers": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "HTTP headers for http transport"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Whether the server is enabled (default: true for install/upsert)"
                    },
                    "expose_mode": {
                        "type": "string",
                        "enum": ["on_demand", "inline"],
                        "description": "How this server's tools are exposed: 'on_demand' (default, via list_mcp_tools/call_mcp_tool without bloating tools/list) or 'inline' (directly in tools/list as mcp_<slug>__*)"
                    }
                },
                "required": ["action"]
            }),
        },
        ToolDefinition {
            name: "manage_harness_imports",
            description: "Discover locally installed AI coding harnesses (opencode, codex, antigravity, claude_code, dsh, hermes), inspect their MCP servers and skills, and toggle 1-click import on or off. Imported MCP servers default to `on_demand` mode (via `list_mcp_tools`/`call_mcp_tool` and `/mcp/<slug>`) and deduplicate identical backends across harnesses; each item can be toggled or switched to `inline` via `manage_local_mcp`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "toggle"],
                        "description": "'list' shows all supported harnesses, whether installed, import status, and their MCP servers/skills; 'toggle' enables or disables importing from a specific harness."
                    },
                    "harness": {
                        "type": "string",
                        "enum": ["opencode", "codex", "antigravity", "claude_code", "dsh", "hermes"],
                        "description": "Target harness ID (required for action='toggle')"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Whether importing from this harness is enabled (required for action='toggle')"
                    }
                },
                "required": ["action"]
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sanitize_slug_normalizes_names() {
        assert_eq!(sanitize_slug("Blender MCP"), "blender-mcp");
        assert_eq!(sanitize_slug("  my_custom.server!! "), "my-custom-server");
        assert_eq!(sanitize_slug("---"), "");
    }

    #[test]
    fn mcp_server_crud_and_snapshot_endpoints() {
        let root = temp_dir("rhm_tools_hub_mcp");
        let cfg_path = root.join("tools_hub.json");

        let srv = LocalMcpServer {
            id: String::new(),
            name: "Blender MCP".to_string(),
            transport: McpTransport::Stdio,
            enabled: true,
            expose_mode: McpExposeMode::default(),
            command: "uvx".to_string(),
            args: vec!["blender-mcp".to_string()],
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            api_key: String::new(),
            source: None,
        };
        let saved = upsert_mcp_server_in(&cfg_path, srv).unwrap();
        assert_eq!(saved.id, "blender-mcp");

        let cfg = load_config_from(&cfg_path);
        let snap = build_snapshot(
            &cfg,
            Some("https://matebook16-mcp.taild3928c.ts.net"),
            &BTreeSet::from(["blender-mcp".to_string()]),
            &BTreeMap::new(),
        );
        assert_eq!(snap.mcp_servers.len(), 1);
        assert_eq!(
            snap.mcp_servers[0].endpoint_url,
            "https://matebook16-mcp.taild3928c.ts.net/mcp/blender-mcp"
        );
        assert_eq!(snap.mcp_servers[0].status, "running");

        set_mcp_enabled_in(&cfg_path, "blender-mcp", false).unwrap();
        let cfg2 = load_config_from(&cfg_path);
        assert!(!cfg2.mcp_servers[0].enabled);

        delete_mcp_server_in(&cfg_path, "blender-mcp").unwrap();
        let cfg3 = load_config_from(&cfg_path);
        assert!(cfg3.mcp_servers.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skills_auto_discovery_toggle_and_delete() {
        let root = temp_dir("rhm_tools_hub_skills");
        let cfg_path = root.join("tools_hub.json");
        let skills_dir = root.join("my_skills");
        fs::create_dir_all(skills_dir.join("code-review")).unwrap();
        fs::write(
            skills_dir.join("code-review/SKILL.md"),
            "---\nname: Code Review\ndescription: Structured PR review checklist\n---\n# Body\n",
        )
        .unwrap();
        fs::write(
            skills_dir.join("quick-note.md"),
            "# Quick Note\nTake concise engineering notes.\n",
        )
        .unwrap();

        set_skills_dir_in(&cfg_path, Some(skills_dir.to_string_lossy().to_string())).unwrap();
        let cfg = load_config_from(&cfg_path);
        let list = scan_skills_in_dir(&effective_skills_dir(&cfg), &cfg.disabled_skills);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "code-review");
        assert_eq!(list[0].name, "Code Review");
        assert_eq!(list[0].description, "Structured PR review checklist");
        assert!(list[0].is_dir);
        assert!(list[0].enabled);
        assert_eq!(list[1].id, "quick-note");
        assert!(!list[1].is_dir);

        set_skill_enabled_in(&cfg_path, "code-review", false).unwrap();
        let cfg2 = load_config_from(&cfg_path);
        let list2 = scan_skills_in_dir(&effective_skills_dir(&cfg2), &cfg2.disabled_skills);
        assert!(!list2[0].enabled);

        delete_skill_in(&cfg_path, "code-review").unwrap();
        assert!(!skills_dir.join("code-review").exists());
        let cfg3 = load_config_from(&cfg_path);
        let list3 = scan_skills_in_dir(&effective_skills_dir(&cfg3), &cfg3.disabled_skills);
        assert_eq!(list3.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skills_nested_category_discovery_ignores_category_docs_and_references() {
        let root = temp_dir("rhm_tools_hub_nested_skills");
        let skills_dir = root.join("hermes_skills");

        // Category 1 with DESCRIPTION.md and nested skill with references/
        fs::create_dir_all(skills_dir.join("software-development/github/references")).unwrap();
        fs::write(
            skills_dir.join("software-development/DESCRIPTION.md"),
            "# Software Development\nCategory description, not a skill.\n",
        )
        .unwrap();
        fs::write(
            skills_dir.join("software-development/github/SKILL.md"),
            "---\nname: github\ndescription: \"GitHub via gh CLI\"\n---\n# GitHub\n",
        )
        .unwrap();
        fs::write(
            skills_dir.join("software-development/github/references/auth.md"),
            "# Auth Reference\nNot a standalone skill.\n",
        )
        .unwrap();

        // Category 2 with another nested skill + hidden dir that must be skipped
        fs::create_dir_all(skills_dir.join("creative/manim-video")).unwrap();
        fs::write(
            skills_dir.join("creative/manim-video/SKILL.md"),
            "---\nname: manim-video\ndescription: \"Math animations\"\n---\n# Manim\n",
        )
        .unwrap();
        fs::create_dir_all(skills_dir.join(".hidden/secret-skill")).unwrap();
        fs::write(
            skills_dir.join(".hidden/secret-skill/SKILL.md"),
            "---\nname: secret\n---\n",
        )
        .unwrap();

        // Duplicate skill folder name in a second category gets disambiguated
        fs::create_dir_all(skills_dir.join("web/github")).unwrap();
        fs::write(
            skills_dir.join("web/github/SKILL.md"),
            "---\nname: Web GitHub\ndescription: \"Web variant\"\n---\n",
        )
        .unwrap();

        let list = scan_skills_in_dir(&skills_dir, &BTreeSet::new());
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(list.len(), 3, "unexpected skills: {ids:?}");
        assert!(ids.contains(&"github"));
        assert!(ids.contains(&"manim-video"));
        assert!(ids.contains(&"web-github"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_api_key_auto_generated_preserved_and_regenerated() {
        let root = temp_dir("rhm_tools_hub_key");
        let cfg_path = root.join("tools_hub.json");

        let srv = LocalMcpServer {
            id: "telegram".to_string(),
            name: "Telegram".to_string(),
            transport: McpTransport::Stdio,
            enabled: true,
            expose_mode: McpExposeMode::default(),
            command: "uv".to_string(),
            args: vec!["run".to_string(), "telegram-mcp".to_string()],
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            api_key: String::new(),
            source: None,
        };
        let saved1 = upsert_mcp_server_in(&cfg_path, srv.clone()).unwrap();
        assert!(saved1.api_key.starts_with("rhm_mcp_"));
        assert!(saved1.api_key.len() > 40);

        // Editing without api_key preserves existing key
        let mut edited = srv;
        edited.name = "Telegram Updated".to_string();
        let saved2 = upsert_mcp_server_in(&cfg_path, edited).unwrap();
        assert_eq!(saved2.api_key, saved1.api_key);

        // Regenerating creates a distinct key
        let regen = regenerate_mcp_api_key_in(&cfg_path, "telegram").unwrap();
        assert_ne!(regen.api_key, saved1.api_key);
        assert!(regen.api_key.starts_with("rhm_mcp_"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detect_mcp_from_pyproject_folder() {
        let root = temp_dir("rhm_tools_hub_detect");
        let proj = root.join("telegram-mcp");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            proj.join("pyproject.toml"),
            "[project]\nname = \"telegram-mcp\"\n[project.scripts]\ntelegram-mcp = \"telegram_mcp:main\"\n",
        )
        .unwrap();

        let detected = detect_mcp_from_folder(&proj).unwrap();
        assert_eq!(detected.id, "telegram-mcp");
        assert_eq!(detected.command, "uv");
        assert_eq!(detected.args[0], "--directory");
        assert_eq!(detected.args[2], "run");
        assert_eq!(detected.args[3], "telegram-mcp");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_github_blob_url_to_raw() {
        assert_eq!(
            normalize_github_raw_url(
                "https://github.com/org/repo/blob/main/skills/my-skill/SKILL.md"
            ),
            "https://raw.githubusercontent.com/org/repo/main/skills/my-skill/SKILL.md"
        );
        assert_eq!(
            normalize_github_raw_url("https://example.com/SKILL.md"),
            "https://example.com/SKILL.md"
        );
    }

    #[test]
    fn install_skill_content_creates_and_parses_skill() {
        let root = temp_dir("rhm_tools_hub_install_skill");
        let skills_dir = root.join("skills");
        let cfg_path = root.join("tools_hub.json");
        let cfg = ToolsHubConfig {
            skills_dir: Some(skills_dir.to_string_lossy().to_string()),
            ..ToolsHubConfig::default()
        };
        save_config_to(&cfg_path, &cfg).unwrap();
        let content =
            "---\nname: Demo Skill\ndescription: Helps with demos\n---\n# Steps\n1. Do it\n";
        let installed = install_skill_content_in(&cfg_path, "demo-skill", content).unwrap();
        assert_eq!(installed.id, "demo-skill");
        assert_eq!(installed.name, "Demo Skill");
        assert_eq!(installed.description, "Helps with demos");
        assert!(skills_dir.join("demo-skill").join("SKILL.md").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expose_mode_defaults_to_on_demand_and_persists_updates() {
        let root = temp_dir("rhm_tools_hub_expose_mode");
        let cfg_path = root.join("tools_hub.json");

        // Legacy JSON without expose_mode deserializes as OnDemand
        let legacy: LocalMcpServer = serde_json::from_value(json!({
            "id": "tg",
            "name": "Telegram",
            "transport": "stdio",
            "enabled": true,
            "command": "uv",
            "args": ["run", "telegram-mcp"]
        }))
        .unwrap();
        assert_eq!(legacy.expose_mode, McpExposeMode::OnDemand);

        let saved = upsert_mcp_server_in(&cfg_path, legacy).unwrap();
        assert_eq!(saved.expose_mode, McpExposeMode::OnDemand);

        let updated = set_mcp_expose_mode_in(&cfg_path, "tg", McpExposeMode::Inline).unwrap();
        assert_eq!(updated.expose_mode, McpExposeMode::Inline);

        let reloaded = load_config_from(&cfg_path);
        assert_eq!(reloaded.mcp_servers[0].expose_mode, McpExposeMode::Inline);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn effective_mcp_servers_deduplicates_identical_imported_backends_and_prefers_manual() {
        let make_stdio =
            |id: &str, cmd: &str, args: &[&str], source: Option<&str>| LocalMcpServer {
                id: id.to_string(),
                name: id.to_string(),
                transport: McpTransport::Stdio,
                enabled: true,
                expose_mode: McpExposeMode::OnDemand,
                command: cmd.to_string(),
                args: args.iter().map(|s| s.to_string()).collect(),
                env: BTreeMap::new(),
                cwd: None,
                url: None,
                headers: BTreeMap::new(),
                api_key: String::new(),
                source: source.map(str::to_string),
            };

        let mut cfg = ToolsHubConfig::default();
        cfg.mcp_servers.push(make_stdio(
            "manual-tg",
            "uv",
            &["run", "telegram-mcp"],
            None,
        ));
        cfg.mcp_expose_modes
            .insert("opencode-blender".to_string(), McpExposeMode::Inline);

        let batch1 = vec![
            make_stdio(
                "opencode-blender",
                "uvx",
                &["blender-mcp"],
                Some("opencode"),
            ),
            make_stdio(
                "opencode-tg",
                "UV",
                &["run", "telegram-mcp"],
                Some("opencode"),
            ),
        ];
        let batch2 = vec![
            make_stdio(
                "antigravity-blender",
                "uvx",
                &["blender-mcp"],
                Some("antigravity"),
            ),
            make_stdio(
                "antigravity-unique",
                "npx",
                &["-y", "unique-mcp"],
                Some("antigravity"),
            ),
        ];

        let merged = merge_effective_mcp_servers(&cfg, vec![batch1, batch2]);
        let ids: Vec<&str> = merged.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["manual-tg", "opencode-blender", "antigravity-unique"]
        );
        assert_eq!(merged[1].expose_mode, McpExposeMode::Inline);
        assert_eq!(merged[2].expose_mode, McpExposeMode::OnDemand);
    }
}
