//! Hosted Claude Plugin layout guards.
//!
//! The `claude.ai` hosted-plugin format keeps everything under `.claude-plugin/` and
//! ships **no** binaries, so this test pins the marketplace metadata, the plugin
//! manifest, and the orchestrator skill in place.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("rhm-core manifest must live two levels below the workspace root")
        .to_path_buf()
}

fn read_text(root: &Path, rel: &str) -> String {
    let path = root.join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("expected {rel} to exist and be readable UTF-8: {e}"))
}

fn parse_json(root: &Path, rel: &str) -> Value {
    let text = read_text(root, rel);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{rel} must be valid JSON: {e}"))
}

#[test]
fn marketplace_json_is_valid_and_points_at_claude_plugin() {
    let root = workspace_root();
    let marketplace = parse_json(&root, ".claude-plugin/marketplace.json");

    assert_eq!(
        marketplace.get("name").and_then(Value::as_str),
        Some("remote-harness-mcp-rs"),
        "marketplace name must match the repository"
    );

    let owner_name = marketplace
        .pointer("/owner/name")
        .and_then(Value::as_str)
        .expect("marketplace must declare an owner name");
    assert_eq!(owner_name, "LevRa7");

    let description = marketplace
        .pointer("/metadata/description")
        .and_then(Value::as_str)
        .expect("marketplace must declare metadata.description");
    assert!(
        description.contains("Remote Harness MCP"),
        "metadata.description should describe Remote Harness MCP, got: {description}"
    );

    let plugins = marketplace
        .get("plugins")
        .and_then(Value::as_array)
        .expect("marketplace must declare a plugins array");

    assert!(!plugins.is_empty(), "plugins array must not be empty");
    for plugin in plugins {
        let source = plugin
            .get("source")
            .and_then(Value::as_str)
            .expect("each plugin must declare a source");
        assert_eq!(
            source, "./claude-plugin",
            "hosted plugins must point at ./claude-plugin, got: {source}"
        );
        assert!(
            plugin.get("name").and_then(Value::as_str).is_some(),
            "each plugin must declare a name"
        );
        assert!(
            plugin.get("description").and_then(Value::as_str).is_some(),
            "each plugin must declare a description"
        );
    }
}

#[test]
fn plugin_json_is_valid_and_has_no_bin_directory() {
    let root = workspace_root();
    let plugin = parse_json(&root, "claude-plugin/.claude-plugin/plugin.json");

    assert_eq!(
        plugin.get("name").and_then(Value::as_str),
        Some("remote-harness-mcp-rs"),
        "plugin name must match the repository"
    );

    assert_eq!(
        plugin.pointer("/author/name").and_then(Value::as_str),
        Some("LevRa7")
    );

    let repo = "https://github.com/LevRa7/remote-harness-mcp-rs";
    for field in ["homepage", "repository"] {
        let value = plugin
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("plugin.json must declare {field}"));
        assert_eq!(value, repo, "{field} must point at the GitHub repository");
    }

    assert_eq!(plugin.get("license").and_then(Value::as_str), Some("MIT"));

    let keywords = plugin
        .get("keywords")
        .and_then(Value::as_array)
        .expect("plugin.json must declare keywords");
    for expected in ["mcp", "remote", "automation", "orchestration", "rust"] {
        assert!(
            keywords.iter().any(|k| k.as_str() == Some(expected)),
            "keywords must include {expected}"
        );
    }

    let description = plugin
        .get("description")
        .and_then(Value::as_str)
        .expect("plugin.json must declare a description");
    assert!(
        description.to_ascii_lowercase().contains("mcp connector"),
        "description must note the node connects as its own MCP connector: {description}"
    );

    // Hosted plugins ship no binaries.
    for forbidden in ["claude-plugin/bin", "bin"] {
        assert!(
            !root.join(forbidden).exists(),
            "hosted plugin layout must not include {forbidden}"
        );
    }
}

#[test]
fn orchestrator_skill_has_valid_frontmatter_and_core_tools() {
    let root = workspace_root();
    let skill = read_text(
        &root,
        "claude-plugin/skills/remote-harness-orchestrator/SKILL.md",
    )
    .replace("\r\n", "\n");

    let body = skill
        .strip_prefix("---\n")
        .expect("SKILL.md must start with YAML frontmatter delimiter");
    let end = body
        .find("\n---")
        .expect("SKILL.md frontmatter must be closed with ---");
    let frontmatter = &body[..end];

    // Minimal, dependency-free frontmatter assertions: every line is `key: value`.
    assert!(
        !frontmatter.trim().is_empty(),
        "frontmatter must not be empty"
    );
    let mut saw_name = false;
    for line in frontmatter.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        assert!(
            line.contains(':'),
            "frontmatter lines must be 'key: value' pairs, got: {line}"
        );
    }
    for line in frontmatter.lines() {
        if let Some(rest) = line.strip_prefix("name:") {
            assert_eq!(
                rest.trim().trim_matches(|c| c == '"' || c == '\''),
                "remote-harness-orchestrator",
                "skill frontmatter name mismatch"
            );
            saw_name = true;
        }
    }
    assert!(
        saw_name,
        "frontmatter must declare name: remote-harness-orchestrator"
    );

    for line in frontmatter.lines() {
        if line.starts_with("description:") {
            assert!(
                line.len() > "description:".len() + 5,
                "description must be substantive"
            );
        }
    }

    for tool in [
        "orchestrator_dispatch",
        "node_control",
        "batch_read",
        "run_job",
    ] {
        assert!(
            skill.contains(tool),
            "SKILL.md must document the core Rust tool `{tool}`"
        );
    }

    // Legacy Python-only tools must not leak into the Rust skill.
    for legacy in ["run_script", "get_orchestration_skill", "system_change"] {
        assert!(
            !skill.contains(legacy),
            "SKILL.md must not reference legacy tool `{legacy}`"
        );
    }
}
