use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct NodePolicy {
    pub workspace: PathBuf,
    pub read_only: bool,
    /// When non-empty, mutating tools may only touch paths under one of these
    /// roots. Relative roots are resolved against [`NodePolicy::workspace`].
    pub write_roots: Vec<PathBuf>,
    pub allow_shell: bool,
    pub allow_desktop_input: bool,
    pub server_name: String,
}

impl Default for NodePolicy {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            read_only: false,
            write_roots: Vec::new(),
            allow_shell: true,
            allow_desktop_input: cfg!(windows),
            server_name: "remote-harness-mcp-rs".to_string(),
        }
    }
}

impl NodePolicy {
    /// Resolve a user-supplied path against the workspace and normalize `.` /
    /// `..` lexically. The returned path is what tool results report and what
    /// the write guards inspect.
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        let candidate = Path::new(raw);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.workspace.join(candidate)
        };
        normalize_lexically(&joined)
    }

    /// Shared guard for every mutating filesystem operation.
    pub fn check_write(&self, target: &Path, raw_path: Option<&str>) -> Result<(), String> {
        if self.read_only {
            return Err("server is in read-only mode".to_string());
        }

        let protected =
            is_protected_git_path(target) || raw_path.is_some_and(is_protected_git_path);
        if protected {
            return Err(format!(
                "protected git path: writing to .git/hooks or .git/config is forbidden: {}",
                target.display()
            ));
        }

        if !self.write_roots.is_empty() && !self.within_write_roots(target) {
            return Err(format!(
                "path is outside allowed write roots: {}",
                target.display()
            ));
        }

        Ok(())
    }

    fn within_write_roots(&self, target: &Path) -> bool {
        let target = canonicalize_lossy(target);
        for root in &self.write_roots {
            let resolved_root = if root.is_absolute() {
                root.clone()
            } else {
                self.workspace.join(root)
            };
            let root = canonicalize_lossy(&resolved_root);
            if path_contains(&root, &target) {
                return true;
            }
        }
        false
    }
}

/// Return True if `path` targets `.git/hooks/*` or `.git/config`.
///
/// The comparison is case-insensitive everywhere and additionally strips NTFS
/// alternate data streams plus trailing dots/spaces on Windows, matching the
/// Python reference guard.
pub fn is_protected_git_path(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return false;
    }

    let lexical = normalize_lexically(path);
    let canonical = canonicalize_lossy(path);
    let mut variants = vec![lexical];
    if !variants.contains(&canonical) {
        variants.push(canonical);
    }

    variants
        .iter()
        .any(|candidate| has_protected_git_segments(candidate))
}

/// Lexically normalize a path: collapse `.` components and apply `..` without
/// touching the filesystem (and without escaping a root).
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() && !result.has_root() {
                    result.push("..");
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                result.push(component.as_os_str());
            }
        }
    }
    result
}

fn has_protected_git_segments(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(normalize_git_part(&part.to_string_lossy())),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect();

    parts.iter().enumerate().any(|(index, part)| {
        part == ".git"
            && parts
                .get(index + 1)
                .is_some_and(|next| next == "hooks" || next == "config")
    })
}

fn normalize_git_part(part: &str) -> String {
    let mut cleaned = part.to_ascii_lowercase();

    if cfg!(windows) {
        // Win32 silently ignores NTFS alternate data streams and trailing dots
        // or spaces, so `.git/config::$DATA` and `.git/config.` both reach the
        // real config file. Match that resolution before comparing segments.
        if let Some(colon) = cleaned.find(':') {
            let drive_letter = cleaned.len() == 2 && cleaned.as_bytes().get(1) == Some(&b':');
            if !drive_letter {
                cleaned.truncate(colon);
            }
        }
        cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    }

    cleaned
}

fn path_contains(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Canonicalize as much of `path` as exists, then append the missing tail. This
/// resolves symlinked parents for write targets that do not exist yet.
fn canonicalize_lossy(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    let mut ancestor = path.to_path_buf();
    let mut missing: Vec<OsString> = Vec::new();

    while let Some(name) = ancestor.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent.to_path_buf();
        if ancestor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }

    normalize_lexically(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_git_paths_are_detected_case_insensitively() {
        assert!(is_protected_git_path(Path::new(
            "/repo/.git/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new("/repo/.git/config")));
        assert!(is_protected_git_path(Path::new(
            "/repo/.GIT/Hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new(
            "/repo/sub/.git/hooks/pre-commit"
        )));
        assert!(is_protected_git_path(Path::new("/repo/sub/../.git/config")));
    }

    #[test]
    fn unrelated_git_paths_are_not_protected() {
        assert!(!is_protected_git_path(Path::new("/repo/.git/config.bak")));
        assert!(!is_protected_git_path(Path::new("/repo/.git/hook")));
        assert!(!is_protected_git_path(Path::new("/repo/.git/objects/abc")));
        assert!(!is_protected_git_path(Path::new("/repo/.gitignore")));
        assert!(!is_protected_git_path(Path::new("/repo/git/config")));
    }

    #[test]
    fn resolve_path_normalizes_parent_components() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        assert_eq!(
            policy.resolve_path("a/../b/./file.txt"),
            PathBuf::from("workspace/b/file.txt")
        );
    }

    #[test]
    fn check_write_blocks_read_only_and_git_paths() {
        let read_only = NodePolicy {
            read_only: true,
            ..NodePolicy::default()
        };
        let error = read_only
            .check_write(Path::new("anything.txt"), None)
            .unwrap_err();
        assert!(error.contains("read-only"));

        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            ..NodePolicy::default()
        };
        let error = policy
            .check_write(Path::new("workspace/.git/config"), None)
            .unwrap_err();
        assert!(error.contains("protected git path"));
    }

    #[test]
    fn write_roots_are_resolved_against_the_workspace() {
        let policy = NodePolicy {
            workspace: PathBuf::from("workspace"),
            write_roots: vec![PathBuf::from("allowed")],
            ..NodePolicy::default()
        };
        assert!(policy
            .check_write(Path::new("workspace/allowed/file.txt"), None)
            .is_ok());
        let error = policy
            .check_write(Path::new("workspace/outside.txt"), None)
            .unwrap_err();
        assert!(error.contains("outside allowed write roots"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_git_path_evasions_are_detected() {
        assert!(is_protected_git_path(Path::new(
            r"C:\repo\.git\config::$DATA"
        )));
        assert!(is_protected_git_path(Path::new(r"C:\repo\.git\config.")));
        assert!(is_protected_git_path(Path::new(
            r"C:\repo\.git\hooks.\pre-commit"
        )));
    }
}
