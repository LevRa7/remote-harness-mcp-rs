//! Declarative CLI harness manifests loaded from `harnesses.d/*.toml`.
//!
//! Manifests are purely declarative data files (never executed during load).
//! Brand-new harnesses declared by manifests always default to `enabled: false`
//! so the user must explicitly opt in before execution.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::orchestrator::config::{
    AgentRole, CliHarnessConfig, CliHarnessKind, HarnessSource, OrchestratorConfig,
};

/// Maximum allowed length for a manifest harness ID.
pub const MAX_MANIFEST_ID_LEN: usize = 48;

/// Declarative TOML manifest for defining or overriding a local CLI harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliManifest {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Option<CliHarnessKind>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args_template: Vec<String>,
    #[serde(default)]
    pub prompt_via_stdin: Option<bool>,
    #[serde(default)]
    pub blocked_patterns: Vec<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub role: Option<AgentRole>,
    #[serde(default)]
    pub mutates_workspace: Option<bool>,
}

/// Result of scanning and parsing `*.toml` manifests from a directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ManifestLoadReport {
    pub dir: PathBuf,
    pub manifests: Vec<CliManifest>,
    pub warnings: Vec<String>,
}

/// Result of applying loaded manifests onto an [`OrchestratorConfig`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ManifestApplyReport {
    pub dir: String,
    pub loaded: usize,
    pub updated: usize,
    pub added: usize,
    pub warnings: Vec<String>,
}

/// Validate a manifest harness ID.
///
/// Rules:
/// - Length must be in `1..=48`.
/// - Must start with ASCII lowercase alphanumeric (`[a-z0-9]`).
/// - All characters must be in `[a-z0-9_-]`.
pub fn validate_manifest_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_MANIFEST_ID_LEN {
        return Err(format!(
            "manifest id '{}' must be between 1 and {} characters long",
            id, MAX_MANIFEST_ID_LEN
        ));
    }
    let mut chars = id.chars();
    let first = chars.next().unwrap();
    if !matches!(first, 'a'..='z' | '0'..='9') {
        return Err(format!(
            "manifest id '{}' must start with a lowercase ASCII letter or digit [a-z0-9]",
            id
        ));
    }
    if !chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-')) {
        return Err(format!("manifest id '{}' may only contain [a-z0-9_-]", id));
    }
    Ok(())
}

/// Load and validate all `*.toml` CLI harness manifests from `dir` in
/// deterministic filename order.
///
/// Missing directories yield an empty report with no warnings. Invalid files,
/// invalid IDs, and duplicate IDs are skipped with warnings (keeping the first
/// valid manifest for any duplicate ID). Never executes any command.
pub fn load_manifests_from_dir(dir: &Path) -> ManifestLoadReport {
    let mut report = ManifestLoadReport {
        dir: dir.to_path_buf(),
        manifests: Vec::new(),
        warnings: Vec::new(),
    };

    if !dir.exists() {
        return report;
    }

    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            report.warnings.push(format!(
                "failed to read manifests directory {}: {err}",
                dir.display()
            ));
            return report;
        }
    };

    let mut toml_paths: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                let is_toml = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
                if is_toml && path.is_file() {
                    let sort_key = entry.file_name().to_string_lossy().into_owned();
                    toml_paths.push((sort_key, path));
                }
            }
            Err(err) => {
                report.warnings.push(format!(
                    "failed to inspect entry in {}: {err}",
                    dir.display()
                ));
            }
        }
    }

    toml_paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    for (file_name, path) in toml_paths {
        let raw = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                report
                    .warnings
                    .push(format!("failed to read manifest '{file_name}': {err}"));
                continue;
            }
        };

        let manifest: CliManifest = match toml::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                report
                    .warnings
                    .push(format!("failed to parse manifest '{file_name}': {err}"));
                continue;
            }
        };

        if let Err(err) = validate_manifest_id(&manifest.id) {
            report
                .warnings
                .push(format!("invalid manifest '{file_name}': {err}"));
            continue;
        }

        if !seen_ids.insert(manifest.id.clone()) {
            report.warnings.push(format!(
                "duplicate manifest id '{}' in '{file_name}'; keeping first definition",
                manifest.id
            ));
            continue;
        }

        report.manifests.push(manifest);
    }

    report
}

/// Apply loaded CLI manifests onto `cfg`.
///
/// - Existing harnesses with matching `id` are updated in place with non-empty
///   manifest fields and marked `HarnessSource::Manifest`, while preserving
///   their existing `enabled` state (never auto-enabling disabled harnesses).
/// - New harnesses require a non-empty `command` and are added with
///   `enabled: false`, `detected: false`, `is_custom: true`, and
///   `source: HarnessSource::Manifest`.
pub fn apply_manifests_to_config(
    cfg: &mut OrchestratorConfig,
    report: &ManifestLoadReport,
) -> ManifestApplyReport {
    let mut apply = ManifestApplyReport {
        dir: report.dir.display().to_string(),
        loaded: report.manifests.len(),
        updated: 0,
        added: 0,
        warnings: report.warnings.clone(),
    };

    for m in &report.manifests {
        if let Some(existing) = cfg.cli_harnesses.iter_mut().find(|h| h.id == m.id) {
            existing.source = HarnessSource::Manifest;

            if let Some(name) = m.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                existing.name = name.to_string();
            }
            if let Some(command) = m
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                existing.command = command.to_string();
            }
            if !m.args_template.is_empty() {
                existing.args_template = m.args_template.clone();
            }
            if let Some(prompt_via_stdin) = m.prompt_via_stdin {
                existing.prompt_via_stdin = prompt_via_stdin;
            }
            if !m.blocked_patterns.is_empty() {
                existing.blocked_patterns = m.blocked_patterns.clone();
            }
            if let Some(default_model) = m
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                existing.default_model = Some(default_model.to_string());
            }
            if let Some(role) = m.role {
                existing.role = role;
            }
            if let Some(mutates_workspace) = m.mutates_workspace {
                existing.mutates_workspace = mutates_workspace;
            }

            apply.updated += 1;
        } else {
            let Some(command) = m
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                apply.warnings.push(format!(
                    "manifest '{}' skipped: new harness requires a non-empty command",
                    m.id
                ));
                continue;
            };

            let name = m
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| m.id.clone());

            let default_model = m
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            cfg.cli_harnesses.push(CliHarnessConfig {
                id: m.id.clone(),
                name,
                kind: m.kind.unwrap_or(CliHarnessKind::Custom),
                enabled: false,
                command: command.to_string(),
                version: None,
                detected: false,
                is_custom: true,
                source: HarnessSource::Manifest,
                args_template: m.args_template.clone(),
                prompt_via_stdin: m.prompt_via_stdin.unwrap_or(false),
                blocked_patterns: m.blocked_patterns.clone(),
                providers: Vec::new(),
                discovered_models: Vec::new(),
                models_updated_at_unix_ms: None,
                allowed_models: Vec::new(),
                default_model,
                role: m.role.unwrap_or_default(),
                mutates_workspace: m.mutates_workspace.unwrap_or(true),
            });

            apply.added += 1;
        }
    }

    apply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rhm_manifests_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn builtin_harness(id: &str, enabled: bool) -> CliHarnessConfig {
        CliHarnessConfig {
            id: id.to_string(),
            name: "Original Builtin".to_string(),
            kind: CliHarnessKind::Codex,
            enabled,
            command: "codex".to_string(),
            version: Some("1.0.0".to_string()),
            detected: true,
            is_custom: false,
            source: HarnessSource::Builtin,
            args_template: vec!["exec".to_string(), "{prompt}".to_string()],
            prompt_via_stdin: false,
            blocked_patterns: Vec::new(),
            providers: Vec::new(),
            discovered_models: vec!["gpt-5".to_string()],
            models_updated_at_unix_ms: Some(12345),
            allowed_models: Vec::new(),
            default_model: Some("gpt-5".to_string()),
            role: AgentRole::Coding,
            mutates_workspace: true,
        }
    }

    #[test]
    fn validate_manifest_id_accepts_and_rejects_strictly() {
        assert!(validate_manifest_id("a").is_ok());
        assert!(validate_manifest_id("0").is_ok());
        assert!(validate_manifest_id("my_harness-01").is_ok());
        assert!(validate_manifest_id(&"a".repeat(48)).is_ok());

        assert!(validate_manifest_id("").is_err());
        assert!(validate_manifest_id(&"a".repeat(49)).is_err());
        assert!(validate_manifest_id("-leading-dash").is_err());
        assert!(validate_manifest_id("_leading_underscore").is_err());
        assert!(validate_manifest_id("UpperCase").is_err());
        assert!(validate_manifest_id("has space").is_err());
        assert!(validate_manifest_id("has.dot").is_err());
        assert!(validate_manifest_id("path/sep").is_err());
    }

    #[test]
    fn load_manifests_missing_dir_returns_empty_without_warnings() {
        let missing =
            std::env::temp_dir().join(format!("rhm_manifests_nonexistent_{}", std::process::id()));
        let _ = fs::remove_dir_all(&missing);
        let report = load_manifests_from_dir(&missing);
        assert_eq!(report.dir, missing);
        assert!(report.manifests.is_empty());
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn load_manifests_parses_toml_sorts_and_rejects_invalid_and_duplicates() {
        let dir = make_temp_dir("parse");

        fs::write(
            dir.join("01_good.toml"),
            r#"
id = "aider"
name = "Aider CLI"
command = "aider"
args_template = ["--yes", "--message", "{prompt}"]
prompt_via_stdin = false
blocked_patterns = ["--no-git", "--danger"]
default_model = "sonnet"
role = "review"
mutates_workspace = false
"#,
        )
        .unwrap();

        // Duplicate id in later-sorted file should be warned and skipped
        fs::write(
            dir.join("02_dup.toml"),
            r#"
id = "aider"
name = "Duplicate Aider"
command = "aider-dup"
"#,
        )
        .unwrap();

        // Invalid id should be warned and skipped
        fs::write(
            dir.join("03_bad_id.toml"),
            r#"
id = "Bad_ID!"
command = "bad"
"#,
        )
        .unwrap();

        // Invalid TOML syntax should be warned and skipped
        fs::write(dir.join("04_broken.toml"), "id = [unclosed").unwrap();

        // Non-TOML file should be ignored silently
        fs::write(dir.join("README.txt"), "ignore me").unwrap();

        let report = load_manifests_from_dir(&dir);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(report.manifests.len(), 1);
        let m = &report.manifests[0];
        assert_eq!(m.id, "aider");
        assert_eq!(m.name.as_deref(), Some("Aider CLI"));
        assert_eq!(m.command.as_deref(), Some("aider"));
        assert_eq!(m.args_template, vec!["--yes", "--message", "{prompt}"]);
        assert_eq!(m.prompt_via_stdin, Some(false));
        assert_eq!(m.blocked_patterns, vec!["--no-git", "--danger"]);
        assert_eq!(m.default_model.as_deref(), Some("sonnet"));
        assert_eq!(m.role, Some(AgentRole::Review));
        assert_eq!(m.mutates_workspace, Some(false));

        assert_eq!(report.warnings.len(), 3);
        assert!(report.warnings.iter().any(|w| w.contains("duplicate")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("invalid manifest")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("failed to parse")));
    }

    #[test]
    fn apply_manifests_builtin_override_preserves_enabled() {
        let mut cfg = OrchestratorConfig::default();
        cfg.cli_harnesses.push(builtin_harness("codex", false));
        cfg.cli_harnesses.push(builtin_harness("claude", true));

        let report = ManifestLoadReport {
            dir: PathBuf::from("/tmp/harnesses.d"),
            manifests: vec![
                CliManifest {
                    id: "codex".to_string(),
                    name: Some("Codex Hardened".to_string()),
                    kind: None,
                    command: Some("/usr/local/bin/codex".to_string()),
                    args_template: vec!["--safe".to_string()],
                    prompt_via_stdin: Some(true),
                    blocked_patterns: vec!["--dangerously-bypass".to_string()],
                    default_model: Some("o3".to_string()),
                    role: Some(AgentRole::Reasoning),
                    mutates_workspace: Some(false),
                },
                CliManifest {
                    id: "claude".to_string(),
                    name: None,
                    kind: None,
                    command: None,
                    args_template: Vec::new(),
                    prompt_via_stdin: None,
                    blocked_patterns: vec!["--skip-permissions".to_string()],
                    default_model: None,
                    role: None,
                    mutates_workspace: None,
                },
            ],
            warnings: Vec::new(),
        };

        let applied = apply_manifests_to_config(&mut cfg, &report);
        assert_eq!(applied.loaded, 2);
        assert_eq!(applied.updated, 2);
        assert_eq!(applied.added, 0);
        assert!(applied.warnings.is_empty());

        let codex = cfg.cli_harnesses.iter().find(|h| h.id == "codex").unwrap();
        assert!(!codex.enabled, "disabled builtin must remain disabled");
        assert_eq!(codex.source, HarnessSource::Manifest);
        assert_eq!(codex.name, "Codex Hardened");
        assert_eq!(codex.command, "/usr/local/bin/codex");
        assert_eq!(codex.args_template, vec!["--safe"]);
        assert!(codex.prompt_via_stdin);
        assert_eq!(codex.blocked_patterns, vec!["--dangerously-bypass"]);
        assert_eq!(codex.default_model.as_deref(), Some("o3"));
        assert_eq!(codex.role, AgentRole::Reasoning);
        assert!(!codex.mutates_workspace);

        let claude = cfg.cli_harnesses.iter().find(|h| h.id == "claude").unwrap();
        assert!(claude.enabled, "enabled builtin must remain enabled");
        assert_eq!(claude.source, HarnessSource::Manifest);
        assert_eq!(claude.name, "Original Builtin");
        assert_eq!(claude.command, "codex");
        assert_eq!(claude.blocked_patterns, vec!["--skip-permissions"]);
    }

    #[test]
    fn apply_manifests_new_harness_defaults_to_disabled_and_requires_command() {
        let mut cfg = OrchestratorConfig::default();
        let report = ManifestLoadReport {
            dir: PathBuf::from("/tmp/harnesses.d"),
            manifests: vec![
                CliManifest {
                    id: "aider".to_string(),
                    name: Some("Aider".to_string()),
                    kind: None,
                    command: Some("aider".to_string()),
                    args_template: vec!["--message".to_string(), "{prompt}".to_string()],
                    prompt_via_stdin: Some(true),
                    blocked_patterns: vec!["--yes-always".to_string()],
                    default_model: Some("claude-sonnet".to_string()),
                    role: Some(AgentRole::Fast),
                    mutates_workspace: Some(false),
                },
                CliManifest {
                    id: "no_cmd".to_string(),
                    name: Some("Missing Command".to_string()),
                    kind: None,
                    command: Some("   ".to_string()),
                    args_template: Vec::new(),
                    prompt_via_stdin: None,
                    blocked_patterns: Vec::new(),
                    default_model: None,
                    role: None,
                    mutates_workspace: None,
                },
            ],
            warnings: Vec::new(),
        };

        let applied = apply_manifests_to_config(&mut cfg, &report);
        assert_eq!(applied.loaded, 2);
        assert_eq!(applied.updated, 0);
        assert_eq!(applied.added, 1);
        assert_eq!(applied.warnings.len(), 1);
        assert!(applied.warnings[0].contains("no_cmd"));

        assert_eq!(cfg.cli_harnesses.len(), 1);
        let aider = &cfg.cli_harnesses[0];
        assert_eq!(aider.id, "aider");
        assert_eq!(aider.name, "Aider");
        assert_eq!(aider.kind, CliHarnessKind::Custom);
        assert!(
            !aider.enabled,
            "new manifest harness must default to disabled"
        );
        assert!(!aider.detected);
        assert!(aider.is_custom);
        assert_eq!(aider.source, HarnessSource::Manifest);
        assert!(aider.prompt_via_stdin);
        assert_eq!(aider.blocked_patterns, vec!["--yes-always"]);
        assert_eq!(aider.default_model.as_deref(), Some("claude-sonnet"));
        assert_eq!(aider.role, AgentRole::Fast);
        assert!(!aider.mutates_workspace);
    }
}
