//! Auto-discovery and one-click import of MCP servers and skills from locally
//! installed AI coding harnesses across Windows, Linux, and macOS:
//! - OpenCode (`opencode`)
//! - Codex (`codex`)
//! - Antigravity (`antigravity` / `agy`)
//! - Claude Code (`claude_code`)
//! - DeepSeek Harness (`dsh`)
//! - Hermes (`hermes`)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools_hub::{
    sanitize_slug, scan_skills_in_dir, LocalMcpServer, McpTransport, SkillEntry,
};

/// Canonical descriptor for a supported external harness.
#[derive(Debug, Clone, Copy)]
pub struct HarnessDescriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub binaries: &'static [&'static str],
}

pub const SUPPORTED_HARNESSES: &[HarnessDescriptor] = &[
    HarnessDescriptor {
        id: "opencode",
        name: "OpenCode",
        binaries: &["opencode"],
    },
    HarnessDescriptor {
        id: "codex",
        name: "Codex",
        binaries: &["codex"],
    },
    HarnessDescriptor {
        id: "antigravity",
        name: "Antigravity",
        binaries: &["agy", "antigravity"],
    },
    HarnessDescriptor {
        id: "claude_code",
        name: "Claude Code",
        binaries: &["claude"],
    },
    HarnessDescriptor {
        id: "dsh",
        name: "DeepSeek Harness",
        binaries: &["dsh"],
    },
    HarnessDescriptor {
        id: "hermes",
        name: "Hermes",
        binaries: &["hermes"],
    },
];

pub fn normalize_harness_id(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase().replace('-', "_");
    match lower.as_str() {
        "opencode" | "open_code" => Some("opencode"),
        "codex" | "openai_codex" => Some("codex"),
        "antigravity" | "agy" => Some("antigravity"),
        "claude_code" | "claude" | "claudecode" => Some("claude_code"),
        "dsh" | "deepseek" | "deepseek_harness" => Some("dsh"),
        "hermes" | "hermes_agent" => Some("hermes"),
        _ => None,
    }
}

pub fn harness_display_name(id: &str) -> &'static str {
    SUPPORTED_HARNESSES
        .iter()
        .find(|h| h.id == id)
        .map(|h| h.name)
        .unwrap_or("Harness")
}

/// Full discovered data for one external harness.
#[derive(Debug, Clone)]
pub struct DiscoveredHarness {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub config_paths: Vec<String>,
    pub skills_dirs: Vec<String>,
    pub mcp_servers: Vec<LocalMcpServer>,
    pub skills: Vec<SkillEntry>,
}

/// Compact UI/API preview of an MCP server inside a detected harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessMcpPreview {
    pub id: String,
    pub name: String,
    pub transport: McpTransport,
    pub detail: String,
    pub enabled: bool,
}

/// Compact UI/API preview of a skill inside a detected harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSkillPreview {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

/// UI/API summary for one external harness shown in Tools Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessImportSummary {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub import_enabled: bool,
    pub config_paths: Vec<String>,
    pub skills_dirs: Vec<String>,
    pub mcp_count: usize,
    pub skill_count: usize,
    pub mcp_servers: Vec<HarnessMcpPreview>,
    pub skills: Vec<HarnessSkillPreview>,
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn appdata_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn xdg_config_dir(home: &Path) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn local_appdata_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env_path("LOCALAPPDATA")
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn binary_on_path(names: &[&str]) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            if dir.join(name).is_file() {
                return true;
            }
            #[cfg(windows)]
            {
                for ext in [".exe", ".cmd", ".bat"] {
                    if dir.join(format!("{name}{ext}")).is_file() {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn push_unique_path(list: &mut Vec<PathBuf>, p: PathBuf) {
    if !list.iter().any(|existing| existing == &p) {
        list.push(p);
    }
}

fn collect_profile_subfiles(profiles_root: &Path, filename: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(profiles_root) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for dir in entries {
        if dir.is_dir() {
            let candidate = dir.join(filename);
            if candidate.is_file() {
                push_unique_path(out, candidate);
            }
        }
    }
}

fn collect_profile_subdirs(profiles_root: &Path, subdir: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(profiles_root) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for dir in entries {
        if dir.is_dir() {
            let candidate = dir.join(subdir);
            if candidate.is_dir() {
                push_unique_path(out, candidate);
            }
        }
    }
}

/// Resolve cross-platform `(candidate_config_files, candidate_skills_dirs, marker_dirs)`
/// for a given harness on Windows, Linux, and macOS.
fn harness_paths(harness_id: &str) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut configs = Vec::new();
    let mut skills = Vec::new();
    let mut markers = Vec::new();

    let Some(home) = home_dir() else {
        return (configs, skills, markers);
    };
    let xdg = xdg_config_dir(&home);
    let appdata = appdata_dir();

    match harness_id {
        "opencode" => {
            if let Some(p) = env_path("OPENCODE_CONFIG") {
                push_unique_path(&mut configs, p);
            }
            let xdg_oc = xdg.join("opencode");
            push_unique_path(&mut markers, xdg_oc.clone());
            push_unique_path(&mut configs, xdg_oc.join("opencode.json"));
            push_unique_path(&mut configs, xdg_oc.join("opencode.jsonc"));
            push_unique_path(&mut configs, xdg_oc.join("config.json"));
            push_unique_path(&mut skills, xdg_oc.join("skills"));
            push_unique_path(&mut skills, xdg_oc.join("skill"));

            let dot_oc = home.join(".config").join("opencode");
            push_unique_path(&mut markers, dot_oc.clone());
            push_unique_path(&mut configs, dot_oc.join("opencode.json"));
            push_unique_path(&mut configs, dot_oc.join("opencode.jsonc"));
            push_unique_path(&mut skills, dot_oc.join("skills"));

            #[cfg(target_os = "macos")]
            {
                let mac_oc = home
                    .join("Library")
                    .join("Application Support")
                    .join("opencode");
                push_unique_path(&mut markers, mac_oc.clone());
                push_unique_path(&mut configs, mac_oc.join("opencode.json"));
                push_unique_path(&mut configs, mac_oc.join("opencode.jsonc"));
                push_unique_path(&mut skills, mac_oc.join("skills"));
            }

            if let Some(ad) = appdata {
                let win_oc = ad.join("opencode");
                push_unique_path(&mut markers, win_oc.clone());
                push_unique_path(&mut configs, win_oc.join("opencode.json"));
                push_unique_path(&mut configs, win_oc.join("opencode.jsonc"));
                push_unique_path(&mut configs, win_oc.join("config.json"));
                push_unique_path(&mut skills, win_oc.join("skills"));
                push_unique_path(&mut skills, ad.join(".opencode").join("skills"));
            }
        }
        "codex" => {
            let mut roots = Vec::new();
            if let Some(ch) = env_path("CODEX_HOME") {
                push_unique_path(&mut roots, ch);
            }
            push_unique_path(&mut roots, home.join(".codex"));
            for root in roots {
                push_unique_path(&mut markers, root.clone());
                push_unique_path(&mut configs, root.join("config.toml"));
                push_unique_path(&mut skills, root.join("skills"));
            }
        }
        "antigravity" => {
            let gem = home.join(".gemini");
            let gem_cfg = gem.join("config");
            let gem_agy = gem.join("antigravity");
            push_unique_path(&mut markers, gem_cfg.clone());
            push_unique_path(&mut markers, gem_agy.clone());
            push_unique_path(&mut configs, gem_cfg.join("mcp_config.json"));
            push_unique_path(&mut configs, gem_agy.join("mcp_config.json"));
            push_unique_path(&mut configs, gem.join("settings.json"));
            push_unique_path(&mut skills, gem_cfg.join("skills"));
            push_unique_path(&mut skills, gem_agy.join("skills"));
            push_unique_path(&mut skills, gem.join("skills"));
            push_unique_path(&mut skills, home.join(".agents").join("skills"));

            if let Some(ad) = appdata {
                let win_agy = ad.join("Antigravity");
                push_unique_path(&mut markers, win_agy.clone());
                push_unique_path(&mut configs, win_agy.join("mcp_config.json"));
            }
            #[cfg(target_os = "macos")]
            {
                let mac_agy = home
                    .join("Library")
                    .join("Application Support")
                    .join("Antigravity");
                push_unique_path(&mut markers, mac_agy.clone());
                push_unique_path(&mut configs, mac_agy.join("mcp_config.json"));
            }
        }
        "claude_code" => {
            if let Some(cc) = env_path("CLAUDE_CONFIG_DIR") {
                push_unique_path(&mut markers, cc.clone());
                push_unique_path(&mut configs, cc.join(".claude.json"));
                push_unique_path(&mut configs, cc.join("settings.json"));
                push_unique_path(&mut configs, cc.join("mcp.json"));
                push_unique_path(&mut skills, cc.join("skills"));
            }
            let dot_claude = home.join(".claude");
            push_unique_path(&mut markers, dot_claude.clone());
            push_unique_path(&mut configs, home.join(".claude.json"));
            push_unique_path(&mut configs, dot_claude.join("settings.json"));
            push_unique_path(&mut configs, dot_claude.join("mcp.json"));
            push_unique_path(&mut skills, dot_claude.join("skills"));
        }
        "dsh" => {
            let mut roots = Vec::new();
            if let Some(dh) = env_path("DSH_HOME") {
                push_unique_path(&mut roots, dh);
            }
            push_unique_path(&mut roots, home.join(".dsh"));
            if let Some(ad) = appdata {
                push_unique_path(&mut roots, ad.join("dsh"));
            }
            #[cfg(target_os = "macos")]
            {
                push_unique_path(
                    &mut roots,
                    home.join("Library").join("Application Support").join("dsh"),
                );
            }
            for root in roots {
                push_unique_path(&mut markers, root.clone());
                push_unique_path(&mut skills, root.join("skills"));
                let profiles = root.join("profiles");
                collect_profile_subfiles(&profiles, "cordis.patch.yml", &mut configs);
                collect_profile_subfiles(&profiles, "cordis.patch.yaml", &mut configs);
                collect_profile_subfiles(&profiles, "cordis.yml", &mut configs);
            }
        }
        "hermes" => {
            let mut roots = Vec::new();
            if let Some(hh) = env_path("HERMES_HOME") {
                push_unique_path(&mut roots, hh);
            }
            push_unique_path(&mut roots, home.join(".hermes"));
            if let Some(ad) = appdata {
                push_unique_path(&mut roots, ad.join("hermes"));
            }
            if let Some(lad) = local_appdata_dir() {
                push_unique_path(&mut roots, lad.join("hermes"));
            }
            for root in roots {
                push_unique_path(&mut markers, root.clone());
                push_unique_path(&mut configs, root.join("config.yaml"));
                push_unique_path(&mut configs, root.join("config.yml"));
                push_unique_path(&mut skills, root.join("skills"));
                let profiles = root.join("profiles");
                collect_profile_subfiles(&profiles, "config.yaml", &mut configs);
                collect_profile_subfiles(&profiles, "config.yml", &mut configs);
                collect_profile_subdirs(&profiles, "skills", &mut skills);
            }
        }
        _ => {}
    }

    (configs, skills, markers)
}

/// Strip `//` line comments, `/* ... */` block comments, and trailing commas
/// from JSONC while respecting quoted strings.
pub fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    let mut in_str = false;
    let mut escape = false;

    while i < len {
        let b = bytes[i];
        if in_str {
            out.push(b as char);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Preserve multi-byte UTF-8 safely
        if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else {
            let ch = input[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    // Remove trailing commas before `}` or `]` outside strings.
    let mut clean = String::with_capacity(out.len());
    let chars: Vec<char> = out.chars().collect();
    let mut idx = 0;
    in_str = false;
    escape = false;
    while idx < chars.len() {
        let c = chars[idx];
        if in_str {
            clean.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_str = false;
            }
            idx += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            clean.push(c);
            idx += 1;
            continue;
        }
        if c == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && (chars[look] == '}' || chars[look] == ']') {
                idx += 1;
                continue;
            }
        }
        clean.push(c);
        idx += 1;
    }
    clean
}

#[allow(clippy::too_many_arguments)]
fn make_imported_mcp(
    harness_id: &str,
    raw_name: &str,
    transport: McpTransport,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    url: Option<String>,
    headers: BTreeMap<String, String>,
) -> Option<LocalMcpServer> {
    let raw_slug = sanitize_slug(raw_name);
    if raw_slug.is_empty() {
        return None;
    }
    match transport {
        McpTransport::Stdio if command.trim().is_empty() => return None,
        McpTransport::Http if url.as_deref().map(str::trim).unwrap_or("").is_empty() => {
            return None
        }
        _ => {}
    }
    let id = sanitize_slug(&format!("{harness_id}-{raw_slug}"));
    Some(LocalMcpServer {
        id,
        name: raw_name.trim().to_string(),
        transport,
        enabled: true,
        expose_mode: crate::tools_hub::McpExposeMode::OnDemand,
        command,
        args,
        env,
        cwd,
        url,
        headers,
        api_key: String::new(),
        source: Some(harness_id.to_string()),
    })
}

fn json_string_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(obj) = val.and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_string());
            } else if v.is_number() || v.is_boolean() {
                map.insert(k.clone(), v.to_string());
            }
        }
    }
    map
}

fn parse_json_mcp_entry(
    harness_id: &str,
    name: &str,
    obj: &serde_json::Map<String, Value>,
) -> Option<LocalMcpServer> {
    if obj.get("disabled").and_then(Value::as_bool) == Some(true)
        || obj.get("enabled").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }

    let url = obj
        .get("url")
        .or_else(|| obj.get("serverUrl"))
        .or_else(|| obj.get("httpUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let type_str = obj
        .get("type")
        .or_else(|| obj.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    let is_http = matches!(
        type_str.as_deref(),
        Some("remote")
            | Some("http")
            | Some("sse")
            | Some("streamable-http")
            | Some("streamable_http")
    ) || (url.is_some() && obj.get("command").is_none());

    if is_http {
        let headers = json_string_map(obj.get("headers"));
        return make_imported_mcp(
            harness_id,
            name,
            McpTransport::Http,
            String::new(),
            Vec::new(),
            BTreeMap::new(),
            None,
            url,
            headers,
        );
    }

    // Stdio: OpenCode supports `command: ["npx", "-y", "pkg"]`, standard MCP uses `command: "npx", args: [...]`.
    let (command, mut args) = match obj.get("command") {
        Some(Value::Array(arr)) => {
            let items: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if items.is_empty() {
                (String::new(), Vec::new())
            } else {
                (items[0].clone(), items[1..].to_vec())
            }
        }
        Some(Value::String(s)) => (s.trim().to_string(), Vec::new()),
        _ => (String::new(), Vec::new()),
    };

    if let Some(arr) = obj.get("args").and_then(Value::as_array) {
        if args.is_empty() {
            args = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
    }

    let env = json_string_map(obj.get("env").or_else(|| obj.get("environment")));
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    make_imported_mcp(
        harness_id,
        name,
        McpTransport::Stdio,
        command,
        args,
        env,
        cwd,
        None,
        BTreeMap::new(),
    )
}

/// Parse JSON / JSONC MCP config (OpenCode, Claude Code, Antigravity).
pub fn parse_json_mcp_config(harness_id: &str, raw: &str) -> Vec<LocalMcpServer> {
    let cleaned = strip_jsonc(raw);
    let Ok(root) = serde_json::from_str::<Value>(&cleaned) else {
        return Vec::new();
    };
    let Some(obj) = root.as_object() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    let mut ingest_map = |map: &serde_json::Map<String, Value>| {
        for (name, val) in map {
            if let Some(entry_obj) = val.as_object() {
                if let Some(srv) = parse_json_mcp_entry(harness_id, name, entry_obj) {
                    if seen.insert(srv.id.clone()) {
                        out.push(srv);
                    }
                }
            }
        }
    };

    if let Some(m) = obj.get("mcpServers").and_then(Value::as_object) {
        ingest_map(m);
    }
    if let Some(m) = obj.get("mcp_servers").and_then(Value::as_object) {
        ingest_map(m);
    }
    if let Some(mcp) = obj.get("mcp").and_then(Value::as_object) {
        if let Some(servers) = mcp.get("servers").and_then(Value::as_object) {
            ingest_map(servers);
        } else {
            // OpenCode V1: servers placed directly under `mcp.<name>`
            ingest_map(mcp);
        }
    }
    out
}

/// Parse Codex `config.toml` `[mcp_servers.<name>]` table.
pub fn parse_codex_toml(raw: &str) -> Vec<LocalMcpServer> {
    let Ok(root) = toml::from_str::<toml::Value>(raw) else {
        return Vec::new();
    };
    let Some(servers) = root.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (name, val) in servers {
        let Some(tbl) = val.as_table() else {
            continue;
        };
        if tbl.get("enabled").and_then(toml::Value::as_bool) == Some(false) {
            continue;
        }
        let url = tbl
            .get("url")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if url.is_some() && tbl.get("command").is_none() {
            let mut headers = BTreeMap::new();
            for key in ["http_headers", "headers"] {
                if let Some(h) = tbl.get(key).and_then(toml::Value::as_table) {
                    for (hk, hv) in h {
                        if let Some(s) = hv.as_str() {
                            headers.insert(hk.clone(), s.to_string());
                        }
                    }
                }
            }
            if let Some(env_var) = tbl
                .get("bearer_token_env_var")
                .and_then(toml::Value::as_str)
            {
                if let Ok(tok) = std::env::var(env_var) {
                    if !tok.trim().is_empty() {
                        headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
                    }
                }
            }
            if let Some(srv) = make_imported_mcp(
                "codex",
                name,
                McpTransport::Http,
                String::new(),
                Vec::new(),
                BTreeMap::new(),
                None,
                url,
                headers,
            ) {
                out.push(srv);
            }
            continue;
        }

        let command = tbl
            .get("command")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let args: Vec<String> = tbl
            .get("args")
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut env = BTreeMap::new();
        if let Some(e) = tbl.get("env").and_then(toml::Value::as_table) {
            for (ek, ev) in e {
                if let Some(s) = ev.as_str() {
                    env.insert(ek.clone(), s.to_string());
                }
            }
        }
        if let Some(arr) = tbl.get("env_vars").and_then(toml::Value::as_array) {
            for item in arr {
                if let Some(var_name) = item.as_str() {
                    if let Ok(val) = std::env::var(var_name) {
                        env.entry(var_name.to_string()).or_insert(val);
                    }
                }
            }
        }
        let cwd = tbl
            .get("cwd")
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if let Some(srv) = make_imported_mcp(
            "codex",
            name,
            McpTransport::Stdio,
            command,
            args,
            env,
            cwd,
            None,
            BTreeMap::new(),
        ) {
            out.push(srv);
        }
    }
    out
}

fn unquote_yaml(raw: &str) -> String {
    let t = raw.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

fn parse_inline_yaml_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Vec::new();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == ',' => {
                let s = unquote_yaml(&cur);
                if !s.is_empty() {
                    out.push(s);
                }
                cur.clear();
            }
            None => cur.push(ch),
        }
    }
    let s = unquote_yaml(&cur);
    if !s.is_empty() {
        out.push(s);
    }
    out
}

/// Strip inline YAML `# comment` outside quotes.
fn strip_yaml_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '#' && (idx == 0 || line[..idx].ends_with(char::is_whitespace)) => {
                return &line[..idx];
            }
            None => {}
        }
    }
    line
}

#[derive(Default)]
struct YamlMcpBuilder {
    name: String,
    transport: Option<String>,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    url: Option<String>,
    headers: BTreeMap<String, String>,
    disabled: bool,
}

impl YamlMcpBuilder {
    fn build(self, harness_id: &str) -> Option<LocalMcpServer> {
        if self.disabled || self.name.trim().is_empty() {
            return None;
        }
        let is_http = matches!(
            self.transport.as_deref(),
            Some("http") | Some("sse") | Some("streamable-http") | Some("remote")
        ) || (self.url.is_some() && self.command.trim().is_empty());
        if is_http {
            make_imported_mcp(
                harness_id,
                &self.name,
                McpTransport::Http,
                String::new(),
                Vec::new(),
                BTreeMap::new(),
                None,
                self.url,
                self.headers,
            )
        } else {
            make_imported_mcp(
                harness_id,
                &self.name,
                McpTransport::Stdio,
                self.command,
                self.args,
                self.env,
                self.cwd,
                None,
                BTreeMap::new(),
            )
        }
    }
}

/// Parse Hermes `config.yaml` top-level `mcp_servers:` mapping.
pub fn parse_hermes_yaml(raw: &str) -> Vec<LocalMcpServer> {
    let mut out = Vec::new();
    let mut in_mcp_servers = false;
    let mut server_indent: Option<usize> = None;
    let mut current: Option<YamlMcpBuilder> = None;
    let mut sub_section: Option<&'static str> = None; // "args" | "env" | "headers"
    let mut sub_indent: usize = 0;

    for raw_line in raw.lines() {
        let line = strip_yaml_comment(raw_line).trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();

        if !in_mcp_servers {
            if indent == 0 && trimmed == "mcp_servers:" {
                in_mcp_servers = true;
            }
            continue;
        }

        if indent == 0 {
            // Left `mcp_servers:` top-level block.
            break;
        }

        if server_indent.is_none() {
            server_indent = Some(indent);
        }
        let srv_ind = server_indent.unwrap();

        if indent == srv_ind && trimmed.ends_with(':') && !trimmed.starts_with('-') {
            if let Some(prev) = current.take() {
                if let Some(srv) = prev.build("hermes") {
                    out.push(srv);
                }
            }
            let name = unquote_yaml(trimmed.trim_end_matches(':'));
            current = Some(YamlMcpBuilder {
                name,
                ..YamlMcpBuilder::default()
            });
            sub_section = None;
            continue;
        }

        let Some(ref mut cur) = current else {
            continue;
        };

        if let Some(sec) = sub_section {
            if indent > sub_indent {
                match sec {
                    "args" => {
                        if let Some(item) = trimmed.strip_prefix('-') {
                            let v = unquote_yaml(item);
                            if !v.is_empty() {
                                cur.args.push(v);
                            }
                        }
                    }
                    "env" => {
                        if let Some((k, v)) = trimmed.split_once(':') {
                            cur.env.insert(unquote_yaml(k), unquote_yaml(v));
                        }
                    }
                    "headers" => {
                        if let Some((k, v)) = trimmed.split_once(':') {
                            cur.headers.insert(unquote_yaml(k), unquote_yaml(v));
                        }
                    }
                    _ => {}
                }
                continue;
            } else {
                sub_section = None;
            }
        }

        if let Some((k, v_raw)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v_raw.trim();
            match key {
                "command" => cur.command = unquote_yaml(val),
                "url" => cur.url = Some(unquote_yaml(val)),
                "cwd" => cur.cwd = Some(unquote_yaml(val)),
                "transport" | "type" => {
                    cur.transport = Some(unquote_yaml(val).to_ascii_lowercase())
                }
                "enabled" if val == "false" => cur.disabled = true,
                "disabled" if val == "true" => cur.disabled = true,
                "args" => {
                    if val.starts_with('[') {
                        cur.args = parse_inline_yaml_list(val);
                    } else if val.is_empty() {
                        sub_section = Some("args");
                        sub_indent = indent;
                    }
                }
                "env" if val.is_empty() => {
                    sub_section = Some("env");
                    sub_indent = indent;
                }
                "headers" if val.is_empty() => {
                    sub_section = Some("headers");
                    sub_indent = indent;
                }
                _ => {}
            }
        }
    }

    if let Some(prev) = current.take() {
        if let Some(srv) = prev.build("hermes") {
            out.push(srv);
        }
    }
    out
}

/// Parse DeepSeek Harness (`dsh`) `cordis.patch.yml` / `cordis.yml` rows for
/// `@deepseek-ai/dsh-mcp-client` entries.
pub fn parse_dsh_yaml(raw: &str) -> Vec<LocalMcpServer> {
    let mut out = Vec::new();
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = strip_yaml_comment(lines[i]).trim_end();
        let trimmed = line.trim();
        if trimmed.contains("@deepseek-ai/dsh-mcp-client") {
            // Find the indent of this plugin entry row (`name: '@deepseek-ai/dsh-mcp-client'`)
            let name_indent = line.len() - line.trim_start_matches(' ').len();
            let mut builder = YamlMcpBuilder::default();
            let mut in_config = false;
            let mut cfg_indent = 0usize;
            let mut sub_sec: Option<&'static str> = None;
            let mut sub_ind = 0usize;

            let mut j = i + 1;
            while j < lines.len() {
                let l = strip_yaml_comment(lines[j]).trim_end();
                let t = l.trim();
                if t.is_empty() {
                    j += 1;
                    continue;
                }
                let ind = l.len() - l.trim_start_matches(' ').len();
                if ind < name_indent || (ind == name_indent && t.starts_with('-')) {
                    break;
                }
                if !in_config {
                    if t == "config:" {
                        in_config = true;
                        cfg_indent = ind;
                    }
                    j += 1;
                    continue;
                }
                if ind <= cfg_indent {
                    break;
                }
                if let Some(sec) = sub_sec {
                    if ind > sub_ind {
                        match sec {
                            "args" => {
                                if let Some(item) = t.strip_prefix('-') {
                                    let v = unquote_yaml(item);
                                    if !v.is_empty() {
                                        builder.args.push(v);
                                    }
                                }
                            }
                            "env" => {
                                if let Some((k, v)) = t.split_once(':') {
                                    let val = unquote_yaml(v);
                                    // Skip JS template expressions like `!!js process.env.FOO`
                                    if !val.starts_with("!!js") {
                                        builder.env.insert(unquote_yaml(k), val);
                                    }
                                }
                            }
                            "headers" => {
                                if let Some((k, v)) = t.split_once(':') {
                                    let val = unquote_yaml(v);
                                    if !val.starts_with("!!js") {
                                        builder.headers.insert(unquote_yaml(k), val);
                                    }
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                        continue;
                    } else {
                        sub_sec = None;
                    }
                }
                if let Some((k, v_raw)) = t.split_once(':') {
                    let key = k.trim();
                    let val = v_raw.trim();
                    match key {
                        "serverName" => builder.name = unquote_yaml(val),
                        "transport" => {
                            builder.transport = Some(unquote_yaml(val).to_ascii_lowercase())
                        }
                        "command" => builder.command = unquote_yaml(val),
                        "url" => builder.url = Some(unquote_yaml(val)),
                        "cwd" => builder.cwd = Some(unquote_yaml(val)),
                        "enabled" if val == "false" => builder.disabled = true,
                        "disabled" if val == "true" => builder.disabled = true,
                        "args" => {
                            if val.starts_with('[') {
                                builder.args = parse_inline_yaml_list(val);
                            } else if val.is_empty() {
                                sub_sec = Some("args");
                                sub_ind = ind;
                            }
                        }
                        "env" if val.is_empty() => {
                            sub_sec = Some("env");
                            sub_ind = ind;
                        }
                        "headers" if val.is_empty() => {
                            sub_sec = Some("headers");
                            sub_ind = ind;
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            if let Some(srv) = builder.build("dsh") {
                out.push(srv);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

/// Discover all 6 supported harnesses on this machine (fast, read-only filesystem
/// + PATH scan).
pub fn discover_all_harnesses() -> Vec<DiscoveredHarness> {
    SUPPORTED_HARNESSES
        .iter()
        .map(discover_single_harness)
        .collect()
}

fn discover_single_harness(desc: &HarnessDescriptor) -> DiscoveredHarness {
    let (candidate_configs, candidate_skills, marker_dirs) = harness_paths(desc.id);

    let mut found_configs = Vec::new();
    let mut mcp_servers = Vec::new();
    let mut seen_mcp = BTreeSet::new();

    for cfg_path in &candidate_configs {
        if !cfg_path.is_file() {
            continue;
        }
        found_configs.push(cfg_path.to_string_lossy().to_string());
        let Ok(raw) = fs::read_to_string(cfg_path) else {
            continue;
        };
        let parsed = match desc.id {
            "codex" => parse_codex_toml(&raw),
            "hermes" => parse_hermes_yaml(&raw),
            "dsh" => parse_dsh_yaml(&raw),
            _ => parse_json_mcp_config(desc.id, &raw),
        };
        for srv in parsed {
            if seen_mcp.insert(srv.id.clone()) {
                mcp_servers.push(srv);
            }
        }
    }

    let mut found_skills_dirs = Vec::new();
    let mut skills = Vec::new();
    let mut seen_skills = BTreeSet::new();
    let empty_disabled = BTreeSet::new();

    for sk_dir in &candidate_skills {
        if !sk_dir.is_dir() {
            continue;
        }
        found_skills_dirs.push(sk_dir.to_string_lossy().to_string());
        for mut sk in scan_skills_in_dir(sk_dir, &empty_disabled) {
            let namespaced_id = sanitize_slug(&format!("{}-{}", desc.id, sk.id));
            if namespaced_id.is_empty() || !seen_skills.insert(namespaced_id.clone()) {
                continue;
            }
            sk.id = namespaced_id;
            sk.source = Some(desc.id.to_string());
            skills.push(sk);
        }
    }

    let has_marker = marker_dirs.iter().any(|d| d.exists());
    let installed = !found_configs.is_empty()
        || !found_skills_dirs.is_empty()
        || has_marker
        || binary_on_path(desc.binaries);

    DiscoveredHarness {
        id: desc.id.to_string(),
        name: desc.name.to_string(),
        installed,
        config_paths: found_configs,
        skills_dirs: found_skills_dirs,
        mcp_servers,
        skills,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_removes_comments_and_trailing_commas() {
        let src = r#"{
            // line comment
            "mcp": {
                /* block comment */
                "servers": {
                    "demo": {
                        "type": "local",
                        "command": ["npx", "-y", "demo-mcp",],
                        "url": "https://example.com//keep-slashes",
                    },
                },
            },
        }"#;
        let cleaned = strip_jsonc(src);
        let val: Value = serde_json::from_str(&cleaned).expect("valid json after strip");
        assert_eq!(
            val["mcp"]["servers"]["demo"]["url"],
            "https://example.com//keep-slashes"
        );
    }

    #[test]
    fn parse_opencode_v2_local_and_remote() {
        let src = r#"{
            "mcp": {
                "servers": {
                    "everything": {
                        "type": "local",
                        "command": ["npx", "-y", "@modelcontextprotocol/server-everything"],
                        "environment": { "LOG_LEVEL": "info" }
                    },
                    "context7": {
                        "type": "remote",
                        "url": "https://mcp.context7.com/mcp"
                    },
                    "off": {
                        "type": "local",
                        "command": ["node", "x.js"],
                        "disabled": true
                    }
                }
            }
        }"#;
        let list = parse_json_mcp_config("opencode", src);
        assert_eq!(list.len(), 2);
        let ev = list.iter().find(|s| s.id == "opencode-everything").unwrap();
        assert_eq!(ev.transport, McpTransport::Stdio);
        assert_eq!(ev.command, "npx");
        assert_eq!(
            ev.args,
            vec!["-y", "@modelcontextprotocol/server-everything"]
        );
        assert_eq!(ev.env.get("LOG_LEVEL").map(String::as_str), Some("info"));
        let c7 = list.iter().find(|s| s.id == "opencode-context7").unwrap();
        assert_eq!(c7.transport, McpTransport::Http);
        assert_eq!(c7.url.as_deref(), Some("https://mcp.context7.com/mcp"));
    }

    #[test]
    fn parse_codex_toml_stdio_and_http() {
        let src = r#"
[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]

[mcp_servers.remote_docs]
url = "https://docs.example.com/mcp"
http_headers = { Authorization = "Bearer tok" }

[mcp_servers.disabled_one]
command = "node"
args = ["x.js"]
enabled = false
"#;
        let list = parse_codex_toml(src);
        assert_eq!(list.len(), 2);
        let gh = list.iter().find(|s| s.id == "codex-github").unwrap();
        assert_eq!(gh.command, "npx");
        assert_eq!(gh.source.as_deref(), Some("codex"));
        let rd = list.iter().find(|s| s.id == "codex-remote-docs").unwrap();
        assert_eq!(rd.transport, McpTransport::Http);
        assert_eq!(
            rd.headers.get("Authorization").map(String::as_str),
            Some("Bearer tok")
        );
    }

    #[test]
    fn parse_hermes_yaml_stdio_and_http() {
        let src = r#"
model:
  default: anthropic/claude-sonnet-4
mcp_servers:
  filesystem:
    command: npx
    args:
      - "-y"
      - "@modelcontextprotocol/server-filesystem"
    env:
      DEBUG: "1"
  docs:
    url: "https://mcp.example.com/mcp"
    headers:
      X-Test: "ok"
other_section:
  foo: bar
"#;
        let list = parse_hermes_yaml(src);
        assert_eq!(list.len(), 2);
        let fs_srv = list.iter().find(|s| s.id == "hermes-filesystem").unwrap();
        assert_eq!(fs_srv.command, "npx");
        assert_eq!(
            fs_srv.args,
            vec!["-y", "@modelcontextprotocol/server-filesystem"]
        );
        assert_eq!(fs_srv.env.get("DEBUG").map(String::as_str), Some("1"));
        let docs = list.iter().find(|s| s.id == "hermes-docs").unwrap();
        assert_eq!(docs.transport, McpTransport::Http);
        assert_eq!(docs.url.as_deref(), Some("https://mcp.example.com/mcp"));
    }

    #[test]
    fn parse_dsh_yaml_mcp_client_rows() {
        let src = r#"
- insert:
    - id: mcp-github
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: github
        transport: stdio
        command: npx
        args: ['-y', '@modelcontextprotocol/server-github']
        env:
          LOG_LEVEL: info
          GITHUB_TOKEN: !!js process.env.GITHUB_TOKEN
    - id: mcp-web
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: web
        transport: streamable-http
        url: https://mcp.deepseekdsh.com/mcp
"#;
        let list = parse_dsh_yaml(src);
        assert_eq!(list.len(), 2);
        let gh = list.iter().find(|s| s.id == "dsh-github").unwrap();
        assert_eq!(gh.command, "npx");
        assert_eq!(gh.args, vec!["-y", "@modelcontextprotocol/server-github"]);
        assert_eq!(gh.env.get("LOG_LEVEL").map(String::as_str), Some("info"));
        assert!(!gh.env.contains_key("GITHUB_TOKEN"));
        let web = list.iter().find(|s| s.id == "dsh-web").unwrap();
        assert_eq!(web.transport, McpTransport::Http);
        assert_eq!(web.url.as_deref(), Some("https://mcp.deepseekdsh.com/mcp"));
    }
}
