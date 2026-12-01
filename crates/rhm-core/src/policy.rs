use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct NodePolicy {
    pub workspace: PathBuf,
    pub read_only: bool,
    pub allow_shell: bool,
    pub allow_desktop_input: bool,
    pub server_name: String,
}

impl Default for NodePolicy {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            read_only: false,
            allow_shell: true,
            allow_desktop_input: cfg!(windows),
            server_name: "remote-harness-mcp-rs".to_string(),
        }
    }
}

impl NodePolicy {
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        let candidate = Path::new(raw);
        if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace.join(candidate)
        }
    }
}
