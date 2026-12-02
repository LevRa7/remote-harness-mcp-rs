/// Pure Windows User PATH (`;` delimited) manipulation with case-insensitive
/// deduplication and trailing-separator normalization.
pub fn normalize_path_entry(entry: &str) -> String {
    let trimmed = entry.trim().trim_matches('"');
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    // Preserve bare drive root like `C:\`
    if without_trailing.len() == 2 && without_trailing.as_bytes()[1] == b':' {
        format!("{without_trailing}\\").to_ascii_lowercase()
    } else {
        without_trailing.replace('/', "\\").to_ascii_lowercase()
    }
}

/// Splits a semicolon-delimited Windows PATH string into non-empty trimmed entries.
pub fn split_path_entries(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

/// Returns `true` if `raw_path` already contains `target` (case- and trailing-slash-insensitive).
pub fn path_contains(raw_path: &str, target: &str) -> bool {
    let norm_target = normalize_path_entry(target);
    if norm_target.is_empty() {
        return false;
    }
    split_path_entries(raw_path)
        .iter()
        .any(|entry| normalize_path_entry(entry) == norm_target)
}

/// Appends `target` to `raw_path` if not already present, deduplicating any duplicate entries
/// while preserving first-seen order. Returns `(updated_path, changed)`.
pub fn add_to_path(raw_path: &str, target: &str) -> (String, bool) {
    let clean_target = target.trim().trim_end_matches(['\\', '/']);
    let norm_target = normalize_path_entry(clean_target);
    if norm_target.is_empty() {
        return (raw_path.to_string(), false);
    }

    let existing = split_path_entries(raw_path);
    let mut seen = Vec::<String>::with_capacity(existing.len() + 1);
    let mut out = Vec::<String>::with_capacity(existing.len() + 1);
    let mut had_duplicates = false;

    for entry in existing {
        let norm = normalize_path_entry(&entry);
        if seen.iter().any(|s| s == &norm) {
            had_duplicates = true;
            continue;
        }
        seen.push(norm);
        out.push(entry);
    }

    let already_present = seen.iter().any(|s| s == &norm_target);
    if !already_present {
        out.push(clean_target.to_string());
    }

    let joined = out.join(";");
    let changed = !already_present || had_duplicates;
    (joined, changed)
}

/// Removes all occurrences of `target` from `raw_path` (case- and trailing-slash-insensitive).
/// Returns `(updated_path, changed)`.
pub fn remove_from_path(raw_path: &str, target: &str) -> (String, bool) {
    let norm_target = normalize_path_entry(target);
    if norm_target.is_empty() {
        return (raw_path.to_string(), false);
    }

    let existing = split_path_entries(raw_path);
    let orig_len = existing.len();
    let kept: Vec<String> = existing
        .into_iter()
        .filter(|entry| normalize_path_entry(entry) != norm_target)
        .collect();

    let changed = kept.len() != orig_len;
    (kept.join(";"), changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_entry_when_missing() {
        let (updated, changed) = add_to_path(r"C:\Windows\System32;C:\Tools", r"D:\Apps\RHM\");
        assert!(changed);
        assert_eq!(updated, r"C:\Windows\System32;C:\Tools;D:\Apps\RHM");
    }

    #[test]
    fn skips_case_and_slash_equivalent_entry() {
        let (updated, changed) = add_to_path(
            r"C:\Tools;C:\Users\Lev\AppData\Local\RemoteHarnessMCP\",
            r"c:\users\lev\appdata\local\remoteharnessmcp",
        );
        assert!(!changed);
        assert_eq!(
            updated,
            r"C:\Tools;C:\Users\Lev\AppData\Local\RemoteHarnessMCP\"
        );
    }

    #[test]
    fn deduplicates_existing_path_entries() {
        let (updated, changed) = add_to_path(r"C:\Tools;c:\tools\;C:\Bin", r"C:\Tools");
        assert!(changed);
        assert_eq!(updated, r"C:\Tools;C:\Bin");
    }

    #[test]
    fn removes_all_matching_entries_case_insensitively() {
        let (updated, changed) = remove_from_path(
            r"C:\Tools;C:\Users\Lev\AppData\Local\RemoteHarnessMCP;c:\users\lev\appdata\local\remoteharnessmcp\;D:\Bin",
            r"C:\Users\Lev\AppData\Local\RemoteHarnessMCP",
        );
        assert!(changed);
        assert_eq!(updated, r"C:\Tools;D:\Bin");
    }

    #[test]
    fn remove_returns_unchanged_when_absent() {
        let (updated, changed) = remove_from_path(r"C:\Tools;D:\Bin", r"E:\Missing");
        assert!(!changed);
        assert_eq!(updated, r"C:\Tools;D:\Bin");
    }

    #[test]
    fn path_contains_handles_slashes_and_quotes() {
        let raw = r#"C:\Tools;"C:\Users\Lev\AppData\Local\RemoteHarnessMCP\""#;
        assert!(path_contains(
            raw,
            r"c:/users/lev/appdata/local/remoteharnessmcp"
        ));
    }
}
