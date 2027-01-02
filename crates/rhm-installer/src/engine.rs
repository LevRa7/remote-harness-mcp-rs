use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{
    build_install_plan, build_uninstall_plan, detect_existing_install, InstallManifest,
    InstallOptions, APP_NAME, APP_VERSION, CLI_SHIM_FILENAME, GITHUB_REPO, MANIFEST_FILENAME,
    NODE_SHIM_FILENAME, OPTIONAL_BINARIES, PRIMARY_BINARY, UNINSTALLER_FILENAME,
};

/// Hard ceiling for a release asset download (150 MB).
pub const MAX_DOWNLOAD_BYTES: u64 = 150 * 1024 * 1024;
/// Hard ceiling for a single file extracted from a release payload ZIP (200 MiB).
pub const MAX_EXTRACTED_ENTRY_BYTES: u64 = 200 * 1024 * 1024;
/// The checksum manifest is tiny; cap it so a hostile server cannot stream
/// unbounded data while it is being fetched.
const MAX_CHECKSUM_BYTES: u64 = 1024 * 1024;
const DOWNLOAD_CHUNK_SIZE: usize = 64 * 1024;
const CHECKSUM_ASSET_NAME: &str = "SHA256SUMS";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Skipped,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub step_id: String,
    pub label: String,
    pub status: StepStatus,
    pub percent: u8,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallResult {
    pub install_dir: String,
    pub version: String,
    pub installed_files: Vec<String>,
    pub added_to_path: bool,
    pub created_shortcuts: bool,
    pub registered_autostart: bool,
    pub installed_hid_driver: bool,
    pub downloaded_from_release: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallResult {
    pub install_dir: String,
    pub removed_files: Vec<String>,
    pub removed_from_path: bool,
    pub removed_shortcuts: bool,
    pub removed_registry: bool,
    pub removed_hid_driver: bool,
}

/// Platform integration boundary so core install/uninstall logic can be tested
/// deterministically in temp directories without mutating host OS state.
pub trait SystemHooks {
    fn add_user_path(&self, dir: &Path) -> Result<bool>;
    fn remove_user_path(&self, dir: &Path) -> Result<bool>;
    fn create_shortcuts(&self, install_dir: &Path, launch_exe: &Path) -> Result<()>;
    fn remove_shortcuts(&self) -> Result<()>;
    fn set_autostart(&self, enabled: bool, launch_exe: &Path) -> Result<()>;
    fn register_uninstaller(
        &self,
        install_dir: &Path,
        uninstaller_exe: &Path,
        version: &str,
        estimated_kb: u32,
    ) -> Result<()>;
    fn unregister_uninstaller(&self) -> Result<()>;
    fn stop_running_processes(&self) -> Result<()>;
    fn launch_installed_app(&self, install_dir: &Path) -> Result<()>;
    fn schedule_self_cleanup(&self, install_dir: &Path) -> Result<()>;
    fn install_hid_driver(&self, install_dir: &Path) -> Result<()>;
    fn uninstall_hid_driver(&self, install_dir: &Path) -> Result<bool>;
}

/// No-op hooks used on non-Windows platforms and as a base for tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSystemHooks;

impl SystemHooks for NoopSystemHooks {
    fn add_user_path(&self, _dir: &Path) -> Result<bool> {
        Ok(true)
    }
    fn remove_user_path(&self, _dir: &Path) -> Result<bool> {
        Ok(true)
    }
    fn create_shortcuts(&self, _install_dir: &Path, _launch_exe: &Path) -> Result<()> {
        Ok(())
    }
    fn remove_shortcuts(&self) -> Result<()> {
        Ok(())
    }
    fn set_autostart(&self, _enabled: bool, _launch_exe: &Path) -> Result<()> {
        Ok(())
    }
    fn register_uninstaller(
        &self,
        _install_dir: &Path,
        _uninstaller_exe: &Path,
        _version: &str,
        _estimated_kb: u32,
    ) -> Result<()> {
        Ok(())
    }
    fn unregister_uninstaller(&self) -> Result<()> {
        Ok(())
    }
    fn stop_running_processes(&self) -> Result<()> {
        Ok(())
    }
    fn launch_installed_app(&self, _install_dir: &Path) -> Result<()> {
        Ok(())
    }
    fn schedule_self_cleanup(&self, _install_dir: &Path) -> Result<()> {
        Ok(())
    }
    fn install_hid_driver(&self, _install_dir: &Path) -> Result<()> {
        Ok(())
    }
    fn uninstall_hid_driver(&self, _install_dir: &Path) -> Result<bool> {
        Ok(false)
    }
}

/// Returns the default platform hooks (`RealSystemHooks` on Windows, `NoopSystemHooks` elsewhere).
pub fn default_hooks() -> Box<dyn SystemHooks> {
    #[cfg(windows)]
    {
        Box::new(crate::win_sys::RealSystemHooks)
    }
    #[cfg(not(windows))]
    {
        Box::new(NoopSystemHooks)
    }
}

/// Executes the full installation flow, streaming progress updates to `on_progress`.
pub fn run_install<F>(
    options: &InstallOptions,
    hooks: &dyn SystemHooks,
    mut on_progress: F,
) -> Result<InstallResult>
where
    F: FnMut(ProgressEvent),
{
    let existing = detect_existing_install(&options.install_dir);
    let _plan = build_install_plan(options, existing.as_ref());

    // Step 1: Prepare directory
    emit(
        &mut on_progress,
        "prepare",
        "Preparing installation directory",
        StepStatus::Running,
        10,
        Some(options.install_dir.display().to_string()),
    );
    fs::create_dir_all(&options.install_dir).with_context(|| {
        permission_hint(format!(
            "Failed to create install directory: {}",
            options.install_dir.display()
        ))
    })?;
    emit(
        &mut on_progress,
        "prepare",
        "Preparing installation directory",
        StepStatus::Done,
        20,
        None,
    );

    // Step 2: Copy or download binaries
    emit(
        &mut on_progress,
        "binaries",
        "Installing rhm-node, tsfunnel & desktop binaries",
        StepStatus::Running,
        30,
        None,
    );
    if existing.is_some() {
        let _ = hooks.stop_running_processes();
    }
    let (mut installed_files, downloaded_from_release) = stage_binaries(options)?;

    // Write Windows console shims (`rhm.cmd` and `rhm-node.cmd`) so CLI commands work in PATH
    #[cfg(windows)]
    {
        let has_desktop = options.install_dir.join("rhm-desktop.exe").is_file();
        let has_node = options.install_dir.join("rhm-node.exe").is_file();
        let shim_content = if has_desktop {
            "@echo off\r\n\"%~dp0rhm-desktop.exe\" --cli %*\r\n"
        } else {
            "@echo off\r\n\"%~dp0rhm-node.exe\" %*\r\n"
        };
        let shim_dest = options.install_dir.join(CLI_SHIM_FILENAME);
        fs::write(&shim_dest, shim_content)
            .with_context(|| permission_hint(format!("Failed to write {}", shim_dest.display())))?;
        if !installed_files
            .iter()
            .any(|f| f.eq_ignore_ascii_case(CLI_SHIM_FILENAME))
        {
            installed_files.push(CLI_SHIM_FILENAME.to_string());
        }
        if has_desktop && !has_node {
            let node_shim_dest = options.install_dir.join(NODE_SHIM_FILENAME);
            fs::write(&node_shim_dest, shim_content).with_context(|| {
                permission_hint(format!("Failed to write {}", node_shim_dest.display()))
            })?;
            if !installed_files
                .iter()
                .any(|f| f.eq_ignore_ascii_case(NODE_SHIM_FILENAME))
            {
                installed_files.push(NODE_SHIM_FILENAME.to_string());
            }
        }
    }

    // Copy running installer binary as rhm-uninstall.exe when not already inside install_dir
    let uninstaller_dest = options.install_dir.join(UNINSTALLER_FILENAME);
    if let Ok(current_exe) = std::env::current_exe() {
        let same_path = paths_equivalent(&current_exe, &uninstaller_dest);
        if !same_path && current_exe.is_file() {
            if fs::copy(&current_exe, &uninstaller_dest).is_ok() {
                installed_files.push(UNINSTALLER_FILENAME.to_string());
            }
        } else if same_path {
            installed_files.push(UNINSTALLER_FILENAME.to_string());
        }
    }

    let detail = if downloaded_from_release {
        format!(
            "Downloaded {} file(s) from GitHub Release",
            installed_files.len()
        )
    } else {
        format!("Installed {} file(s)", installed_files.len())
    };
    emit(
        &mut on_progress,
        "binaries",
        "Installing rhm-node, tsfunnel & desktop binaries",
        StepStatus::Done,
        55,
        Some(detail),
    );

    // Step 3: User PATH
    let added_to_path = if options.add_to_path {
        emit(
            &mut on_progress,
            "path",
            "Updating User PATH environment variable",
            StepStatus::Running,
            65,
            None,
        );
        hooks.add_user_path(&options.install_dir)?;
        emit(
            &mut on_progress,
            "path",
            "Updating User PATH environment variable",
            StepStatus::Done,
            72,
            None,
        );
        true
    } else {
        emit(
            &mut on_progress,
            "path",
            "Updating User PATH environment variable",
            StepStatus::Skipped,
            72,
            Some("Skipped by user option".to_string()),
        );
        false
    };

    // Determine primary launch target (prefer rhm-desktop.exe if present, else rhm-node.exe)
    let launch_exe = preferred_launch_executable(&options.install_dir);

    // Step 4: Shortcuts
    let created_shortcuts = if options.create_shortcuts {
        emit(
            &mut on_progress,
            "shortcuts",
            "Creating Start Menu & Desktop shortcuts",
            StepStatus::Running,
            78,
            None,
        );
        hooks.create_shortcuts(&options.install_dir, &launch_exe)?;
        emit(
            &mut on_progress,
            "shortcuts",
            "Creating Start Menu & Desktop shortcuts",
            StepStatus::Done,
            85,
            None,
        );
        true
    } else {
        emit(
            &mut on_progress,
            "shortcuts",
            "Creating Start Menu & Desktop shortcuts",
            StepStatus::Skipped,
            85,
            Some("Skipped by user option".to_string()),
        );
        false
    };

    // Step 5: Optional Virtual Peripheral (HID) Driver & Broker Service
    let installed_hid_driver = if options.install_hid_driver {
        emit(
            &mut on_progress,
            "hid_driver",
            "Installing virtual peripheral (HID) driver & broker service",
            StepStatus::Running,
            88,
            None,
        );
        hooks.install_hid_driver(&options.install_dir)?;
        emit(
            &mut on_progress,
            "hid_driver",
            "Installing virtual peripheral (HID) driver & broker service",
            StepStatus::Done,
            92,
            None,
        );
        true
    } else {
        emit(
            &mut on_progress,
            "hid_driver",
            "Installing virtual peripheral (HID) driver & broker service",
            StepStatus::Skipped,
            92,
            Some("Skipped by user option".to_string()),
        );
        false
    };

    // Step 6: Register Uninstaller, Autostart & Manifest
    emit(
        &mut on_progress,
        "register",
        "Registering Windows Uninstaller & Tray autostart",
        StepStatus::Running,
        95,
        None,
    );
    hooks.set_autostart(options.autostart_tray, &launch_exe)?;

    let estimated_kb = estimate_dir_kb(&options.install_dir);
    hooks.register_uninstaller(
        &options.install_dir,
        &uninstaller_dest,
        APP_VERSION,
        estimated_kb,
    )?;

    let manifest = InstallManifest {
        app_name: APP_NAME.to_string(),
        version: APP_VERSION.to_string(),
        install_dir: options.install_dir.display().to_string(),
        installed_files: installed_files.clone(),
        added_to_path,
        created_shortcuts,
        registered_autostart: options.autostart_tray,
        installed_hid_driver,
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)?;
    fs::write(options.install_dir.join(MANIFEST_FILENAME), manifest_json)?;

    emit(
        &mut on_progress,
        "register",
        "Registering Windows Uninstaller & Tray autostart",
        StepStatus::Done,
        100,
        None,
    );

    Ok(InstallResult {
        install_dir: options.install_dir.display().to_string(),
        version: APP_VERSION.to_string(),
        installed_files,
        added_to_path,
        created_shortcuts,
        registered_autostart: options.autostart_tray,
        installed_hid_driver,
        downloaded_from_release,
    })
}

/// Executes the full uninstallation flow, streaming progress updates to `on_progress`.
pub fn run_uninstall<F>(
    install_dir: &Path,
    hooks: &dyn SystemHooks,
    mut on_progress: F,
) -> Result<UninstallResult>
where
    F: FnMut(ProgressEvent),
{
    let _plan = build_uninstall_plan(install_dir);

    // Step 1: Stop running processes
    emit(
        &mut on_progress,
        "stop_processes",
        "Stopping running Remote Harness processes",
        StepStatus::Running,
        15,
        None,
    );
    let _ = hooks.stop_running_processes();
    emit(
        &mut on_progress,
        "stop_processes",
        "Stopping running Remote Harness processes",
        StepStatus::Done,
        25,
        None,
    );

    // Step 2: Remove optional HID driver & broker service if installed
    let existing_before_uninstall = detect_existing_install(install_dir);
    let had_hid_driver = existing_before_uninstall
        .as_ref()
        .is_some_and(|e| e.installed_hid_driver);
    let removed_hid_driver = if had_hid_driver {
        emit(
            &mut on_progress,
            "hid_driver",
            "Removing virtual peripheral (HID) driver & broker service",
            StepStatus::Running,
            28,
            None,
        );
        let removed = hooks.uninstall_hid_driver(install_dir)?;
        emit(
            &mut on_progress,
            "hid_driver",
            "Removing virtual peripheral (HID) driver & broker service",
            StepStatus::Done,
            32,
            None,
        );
        removed
    } else {
        emit(
            &mut on_progress,
            "hid_driver",
            "Removing virtual peripheral (HID) driver & broker service",
            StepStatus::Skipped,
            32,
            Some("Not installed".to_string()),
        );
        false
    };

    // Step 3: Remove shortcuts
    emit(
        &mut on_progress,
        "shortcuts",
        "Removing Start Menu & Desktop shortcuts",
        StepStatus::Running,
        35,
        None,
    );
    hooks.remove_shortcuts()?;
    emit(
        &mut on_progress,
        "shortcuts",
        "Removing Start Menu & Desktop shortcuts",
        StepStatus::Done,
        45,
        None,
    );

    // Step 3: Remove registry entries (Run + Uninstall)
    emit(
        &mut on_progress,
        "registry",
        "Removing autostart & Add/Remove Programs entries",
        StepStatus::Running,
        55,
        None,
    );
    let dummy_exe = install_dir.join(PRIMARY_BINARY);
    hooks.set_autostart(false, &dummy_exe)?;
    hooks.unregister_uninstaller()?;
    emit(
        &mut on_progress,
        "registry",
        "Removing autostart & Add/Remove Programs entries",
        StepStatus::Done,
        65,
        None,
    );

    // Step 4: Remove User PATH
    emit(
        &mut on_progress,
        "path",
        "Cleaning User PATH environment variable",
        StepStatus::Running,
        75,
        None,
    );
    let removed_from_path = hooks.remove_user_path(install_dir)?;
    emit(
        &mut on_progress,
        "path",
        "Cleaning User PATH environment variable",
        StepStatus::Done,
        82,
        None,
    );

    // Step 5: Remove installed binaries and manifest
    emit(
        &mut on_progress,
        "files",
        "Removing installed binaries and manifest",
        StepStatus::Running,
        90,
        None,
    );
    let mut removed_files = Vec::new();
    let current_exe = std::env::current_exe().ok();

    let mut candidates = vec![
        PRIMARY_BINARY.to_string(),
        CLI_SHIM_FILENAME.to_string(),
        NODE_SHIM_FILENAME.to_string(),
        MANIFEST_FILENAME.to_string(),
        UNINSTALLER_FILENAME.to_string(),
    ];
    for opt in OPTIONAL_BINARIES {
        candidates.push((*opt).to_string());
    }
    if let Some(existing) = detect_existing_install(install_dir) {
        for f in existing.installed_files {
            // The manifest lives inside the (possibly user-writable) install
            // directory. Never trust it to name a path outside that directory:
            // reject `..`, absolute paths, nested paths and Windows ADS names.
            if !is_safe_installed_file_name(&f) {
                continue;
            }
            if !candidates.contains(&f) {
                candidates.push(f);
            }
        }
    }

    let mut needs_self_cleanup = false;
    for name in candidates {
        if !is_safe_installed_file_name(&name) {
            continue;
        }
        let path = install_dir.join(&name);
        if !path.is_file() {
            continue;
        }
        if let Some(ref cur) = current_exe {
            if paths_equivalent(cur, &path) {
                needs_self_cleanup = true;
                continue;
            }
        }
        if fs::remove_file(&path).is_ok() {
            removed_files.push(name);
        }
    }

    if needs_self_cleanup {
        let _ = hooks.schedule_self_cleanup(install_dir);
    } else if install_dir.is_dir() {
        // Remove directory if empty
        let _ = fs::remove_dir(install_dir);
    }

    emit(
        &mut on_progress,
        "files",
        "Removing installed binaries and manifest",
        StepStatus::Done,
        100,
        None,
    );

    Ok(UninstallResult {
        install_dir: install_dir.display().to_string(),
        removed_files,
        removed_from_path,
        removed_shortcuts: true,
        removed_registry: true,
        removed_hid_driver,
    })
}

/// Returns `rhm-desktop.exe` if present in `install_dir`, otherwise `rhm-node.exe`.
pub fn preferred_launch_executable(install_dir: &Path) -> PathBuf {
    let desktop = install_dir.join("rhm-desktop.exe");
    if desktop.is_file() {
        desktop
    } else {
        install_dir.join(PRIMARY_BINARY)
    }
}

fn emit<F: FnMut(ProgressEvent)>(
    cb: &mut F,
    step_id: &str,
    label: &str,
    status: StepStatus,
    percent: u8,
    detail: Option<String>,
) {
    cb(ProgressEvent {
        step_id: step_id.to_string(),
        label: label.to_string(),
        status,
        percent,
        detail,
    });
}

fn permission_hint(base: String) -> String {
    #[cfg(windows)]
    {
        if crate::win_sys::is_low_integrity_process() {
            return format!(
                "{base} (installer is running at Windows Low Integrity Level — copy it to Downloads or run `icacls <installer.exe> /setintegritylevel Medium`)"
            );
        }
    }
    base
}

/// Returns true when `name` is a single relative filename whose joined path
/// stays directly inside the install directory.
///
/// This is used for `installed_files` read back from
/// `.rhm-install-manifest.json`. The manifest is attacker-reachable (the install
/// directory is user-writable), so an entry like `..\..\Windows\System32\x.dll`,
/// `C:\Windows\x.dll` or `sub/dir/file` must never be joined to `install_dir`.
fn is_safe_installed_file_name(name: &str) -> bool {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
    {
        return false;
    }
    let mut components = Path::new(name).components();
    let first = components.next();
    matches!(first, Some(std::path::Component::Normal(component)) if component == std::ffi::OsStr::new(name))
        && components.next().is_none()
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn estimate_dir_kb(dir: &Path) -> u32 {
    let mut total_bytes: u64 = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    total_bytes = total_bytes.saturating_add(meta.len());
                }
            }
        }
    }
    ((total_bytes / 1024).max(1)).min(u32::MAX as u64) as u32
}

fn resolve_source_dir(options: &InstallOptions) -> Option<PathBuf> {
    if let Some(ref explicit) = options.source_dir {
        if explicit.is_dir() {
            return Some(explicit.clone());
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

#[cfg(rhm_embedded_payload)]
const EMBEDDED_PAYLOAD_ZIP: &[u8] = include_bytes!(env!("RHM_EMBEDDED_PAYLOAD_PATH"));

#[cfg_attr(not(rhm_embedded_payload), allow(dead_code))]
fn extract_payload_zip(bytes: &[u8], install_dir: &Path) -> Result<Vec<String>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut allowed = vec![PRIMARY_BINARY];
    allowed.extend_from_slice(OPTIONAL_BINARIES);

    let mut installed = Vec::new();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let file_name = file.name()?;
        let Some(file_name) = Path::new(file_name.as_ref())
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
        else {
            continue;
        };
        if allowed.iter().any(|a| a.eq_ignore_ascii_case(&file_name)) {
            let dst = install_dir.join(&file_name);
            extract_zip_entry_limited(&mut file, &dst, MAX_EXTRACTED_ENTRY_BYTES)?;
            installed.push(file_name);
        }
    }
    Ok(installed)
}

/// Stream one ZIP entry to `dst`, refusing entries larger than `max_bytes`.
///
/// A `Take` limit one byte above the cap keeps a malicious or corrupt archive
/// from making the installer allocate/read an unbounded amount of data. Any
/// partial output is removed when writing fails or the cap is exceeded.
fn extract_zip_entry_limited<R: Read>(reader: R, dst: &Path, max_bytes: u64) -> Result<u64> {
    let mut out = fs::File::create(dst)
        .with_context(|| permission_hint(format!("Failed to write {}", dst.display())))?;
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let result = io::copy(&mut limited, &mut out)
        .with_context(|| format!("Failed to extract {}", dst.display()))
        .and_then(|copied| {
            if copied > max_bytes {
                bail!(
                    "refusing to extract {}: ZIP entry exceeds the {max_bytes}-byte limit",
                    dst.display()
                );
            }
            Ok(copied)
        });
    drop(out);
    if result.is_err() {
        let _ = fs::remove_file(dst);
    }
    result
}

fn copy_from_dir(src_dir: &Path, install_dir: &Path) -> Result<Vec<String>> {
    let mut copied = Vec::new();
    let mut names = vec![PRIMARY_BINARY];
    names.extend_from_slice(OPTIONAL_BINARIES);

    for name in names {
        let src = src_dir.join(name);
        if src.is_file() {
            let dst = install_dir.join(name);
            if !paths_equivalent(&src, &dst) {
                fs::copy(&src, &dst).with_context(|| {
                    permission_hint(format!(
                        "Failed to copy {} to {}",
                        src.display(),
                        dst.display()
                    ))
                })?;
            }
            copied.push(name.to_string());
        }
    }
    Ok(copied)
}

fn stage_binaries(options: &InstallOptions) -> Result<(Vec<String>, bool)> {
    // 1. Explicit --source-dir takes highest precedence (tests & custom offline staging).
    if let Some(ref explicit) = options.source_dir {
        if explicit.is_dir() {
            let copied = copy_from_dir(explicit, &options.install_dir)?;
            if copied.iter().any(|f| f == PRIMARY_BINARY) {
                return Ok((copied, false));
            }
        }
    }

    // 2. Self-contained embedded payload compiled into rhm-installer.exe.
    #[cfg(rhm_embedded_payload)]
    {
        let extracted = extract_payload_zip(EMBEDDED_PAYLOAD_ZIP, &options.install_dir)
            .context("Failed to extract embedded installer payload")?;
        if extracted
            .iter()
            .any(|f| f.eq_ignore_ascii_case(PRIMARY_BINARY))
        {
            return Ok((extracted, false));
        }
    }

    // 3. Loose binaries alongside the installer executable.
    if let Some(src_dir) = resolve_source_dir(options) {
        let copied = copy_from_dir(&src_dir, &options.install_dir)?;
        if copied.iter().any(|f| f == PRIMARY_BINARY) {
            return Ok((copied, false));
        }
    }

    if !options.allow_download {
        bail!(
            "{PRIMARY_BINARY} was not found alongside the installer and --offline was specified."
        );
    }

    let downloaded = download_latest_release_binaries(&options.install_dir)?;
    Ok((downloaded, true))
}

#[derive(Deserialize)]
struct GithubRelease {
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

/// Parse a GNU `SHA256SUMS` file into filename -> lowercase SHA-256.
///
/// Lines may use one or two spaces or ` *filename`, and may contain CRLF,
/// BOM/comment/blank lines and filenames with spaces. Malformed or non-SHA-256
/// lines are ignored.
fn parse_sha256sums(contents: &str) -> BTreeMap<String, String> {
    let mut checksums = BTreeMap::new();
    for raw_line in contents.lines() {
        let line = raw_line
            .trim_end_matches('\r')
            .trim_start_matches('\u{feff}')
            .trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(separator) = line.find(char::is_whitespace) else {
            continue;
        };
        let digest = &line[..separator];
        if digest.len() != 64
            || !digest
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            continue;
        }
        let remainder = line[separator..].trim_start();
        let filename = remainder.strip_prefix('*').unwrap_or(remainder).trim();
        if filename.is_empty() {
            continue;
        }
        checksums.insert(filename.to_string(), digest.to_ascii_lowercase());
    }
    checksums
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(hasher.finalize().as_slice())
}

/// Fail-closed checksum enforcement: the asset must be listed in `SHA256SUMS`
/// and its digest must match exactly.
fn verify_asset_checksum(
    asset_name: &str,
    bytes: &[u8],
    checksums: &BTreeMap<String, String>,
) -> Result<()> {
    let expected = checksums
        .get(asset_name)
        .map(String::as_str)
        .ok_or_else(|| {
            anyhow!(
                "refusing an unverified install: {CHECKSUM_ASSET_NAME} does not list {asset_name}"
            )
        })?;
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("checksum mismatch for {asset_name}: published {expected}, downloaded {actual}");
    }
    Ok(())
}

/// Read at most `max_bytes` from `reader`, aborting as soon as the streamed
/// byte counter exceeds the limit so unbounded data is never buffered.
fn read_limited<R: Read>(reader: &mut R, max_bytes: u64) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut buffer = vec![0_u8; DOWNLOAD_CHUNK_SIZE];
    let mut total: u64 = 0;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err).context("failed while reading the download stream"),
        };
        total = total.saturating_add(read as u64);
        if total > max_bytes {
            bail!("download exceeds the {max_bytes}-byte limit; refusing to continue");
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Ok(body)
}

fn download_bytes_limited(
    client: &reqwest::blocking::Client,
    url: &str,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("Failed to download {label} from {url}"))?
        .error_for_status()
        .with_context(|| format!("Download of {label} returned an error status"))?;
    if let Some(length) = response.content_length() {
        if length > max_bytes {
            bail!(
                "refusing to download {label}: announced size {length} bytes exceeds the \
                 {max_bytes}-byte limit"
            );
        }
    }
    let mut response = response;
    read_limited(&mut response, max_bytes)
        .with_context(|| format!("Failed to download {label} from {url}"))
}

fn download_checksums(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<BTreeMap<String, String>> {
    let bytes = download_bytes_limited(client, url, MAX_CHECKSUM_BYTES, CHECKSUM_ASSET_NAME)?;
    let text = String::from_utf8(bytes)
        .with_context(|| format!("{CHECKSUM_ASSET_NAME} was not valid UTF-8"))?;
    let checksums = parse_sha256sums(&text);
    if checksums.is_empty() {
        bail!("refusing an unverified install: {CHECKSUM_ASSET_NAME} contains no usable checksums");
    }
    Ok(checksums)
}

fn has_arch_token(lower_name: &str, aliases: &[&str]) -> bool {
    let bytes = lower_name.as_bytes();
    aliases.iter().any(|alias| {
        lower_name.match_indices(alias).any(|(start, matched)| {
            let end = start + matched.len();
            let left_ok = start == 0 || matches!(bytes[start - 1], b'-' | b'_' | b'.');
            let right_ok = end == bytes.len() || matches!(bytes[end], b'-' | b'_' | b'.');
            left_ok && right_ok
        })
    })
}

fn windows_zip_arch(lower_name: &str) -> Option<&'static str> {
    // Check x86_64 aliases before x86 so `x86_64` is never misclassified as `x86`.
    if has_arch_token(lower_name, &["x86_64", "x86-64", "x64", "amd64"]) {
        Some("x86_64")
    } else if has_arch_token(lower_name, &["arm64", "aarch64"]) {
        Some("aarch64")
    } else if has_arch_token(lower_name, &["x86", "i686"]) {
        Some("x86")
    } else {
        None
    }
}

fn select_windows_release_asset<'a>(
    assets: &'a [GithubAsset],
    arch: &str,
) -> Option<&'a GithubAsset> {
    let is_windows_zip = |asset: &&GithubAsset| {
        let lower = asset.name.to_ascii_lowercase();
        lower.contains("windows") && lower.ends_with(".zip")
    };

    assets
        .iter()
        .filter(is_windows_zip)
        .find(|asset| windows_zip_arch(&asset.name.to_ascii_lowercase()) == Some(arch))
        .or_else(|| {
            assets
                .iter()
                .filter(is_windows_zip)
                .find(|asset| windows_zip_arch(&asset.name.to_ascii_lowercase()).is_none())
        })
        .or_else(|| {
            assets
                .iter()
                .find(|asset| asset.name.eq_ignore_ascii_case(PRIMARY_BINARY))
        })
}

fn download_latest_release_binaries(install_dir: &Path) -> Result<Vec<String>> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!("rhm-installer/{APP_VERSION}"))
        .build()?;

    let release: GithubRelease = client
        .get(&url)
        .send()
        .with_context(|| format!("Failed to query GitHub Releases at {url}"))?
        .error_for_status()
        .context("GitHub Releases API returned an error status")?
        .json()
        .context("Failed to parse GitHub Release JSON")?;

    // SEC-06: never install a release asset without a published checksum.
    // Missing SHA256SUMS, a missing asset entry, or a digest mismatch all fail
    // closed before any bytes are written to the install directory.
    let checksum_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUM_ASSET_NAME))
        .with_context(|| {
            format!(
                "Refusing to install an unverified release: {CHECKSUM_ASSET_NAME} is not published"
            )
        })?;
    let checksums = download_checksums(&client, &checksum_asset.browser_download_url)?;

    // Prefer an architecture-matching Windows zip bundle, else an untagged Windows zip or direct rhm-node.exe asset
    let asset = select_windows_release_asset(&release.assets, std::env::consts::ARCH)
        .with_context(|| {
            format!(
                "No Windows ({}) binary asset found in the latest GitHub Release",
                std::env::consts::ARCH
            )
        })?;

    let bytes = download_bytes_limited(
        &client,
        &asset.browser_download_url,
        MAX_DOWNLOAD_BYTES,
        &asset.name,
    )?;
    verify_asset_checksum(&asset.name, &bytes, &checksums)?;

    let mut installed = Vec::new();
    if asset.name.to_ascii_lowercase().ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
        let mut allowed = vec![PRIMARY_BINARY];
        allowed.extend_from_slice(OPTIONAL_BINARIES);

        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let file_name = file.name()?;
            let Some(file_name) = Path::new(file_name.as_ref())
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
            else {
                continue;
            };
            if allowed.iter().any(|a| a.eq_ignore_ascii_case(&file_name)) {
                let dst = install_dir.join(&file_name);
                extract_zip_entry_limited(&mut file, &dst, MAX_EXTRACTED_ENTRY_BYTES)?;
                installed.push(file_name);
            }
        }
    } else {
        fs::write(install_dir.join(PRIMARY_BINARY), &bytes)?;
        installed.push(PRIMARY_BINARY.to_string());
    }

    if !installed
        .iter()
        .any(|f| f.eq_ignore_ascii_case(PRIMARY_BINARY))
    {
        bail!("Downloaded release archive did not contain {PRIMARY_BINARY}");
    }

    Ok(installed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockHooks {
        path_added: Mutex<Vec<PathBuf>>,
        path_removed: Mutex<Vec<PathBuf>>,
        shortcuts_created: Mutex<bool>,
        shortcuts_removed: Mutex<bool>,
        autostart_state: Mutex<Option<bool>>,
        uninstaller_registered: Mutex<bool>,
        uninstaller_removed: Mutex<bool>,
        hid_driver_installed: Mutex<bool>,
        hid_driver_uninstalled: Mutex<bool>,
    }

    impl SystemHooks for MockHooks {
        fn add_user_path(&self, dir: &Path) -> Result<bool> {
            self.path_added.lock().unwrap().push(dir.to_path_buf());
            Ok(true)
        }
        fn remove_user_path(&self, dir: &Path) -> Result<bool> {
            self.path_removed.lock().unwrap().push(dir.to_path_buf());
            Ok(true)
        }
        fn create_shortcuts(&self, _install_dir: &Path, _launch_exe: &Path) -> Result<()> {
            *self.shortcuts_created.lock().unwrap() = true;
            Ok(())
        }
        fn remove_shortcuts(&self) -> Result<()> {
            *self.shortcuts_removed.lock().unwrap() = true;
            Ok(())
        }
        fn set_autostart(&self, enabled: bool, _launch_exe: &Path) -> Result<()> {
            *self.autostart_state.lock().unwrap() = Some(enabled);
            Ok(())
        }
        fn register_uninstaller(
            &self,
            _install_dir: &Path,
            _uninstaller_exe: &Path,
            _version: &str,
            _estimated_kb: u32,
        ) -> Result<()> {
            *self.uninstaller_registered.lock().unwrap() = true;
            Ok(())
        }
        fn unregister_uninstaller(&self) -> Result<()> {
            *self.uninstaller_removed.lock().unwrap() = true;
            Ok(())
        }
        fn stop_running_processes(&self) -> Result<()> {
            Ok(())
        }
        fn launch_installed_app(&self, _install_dir: &Path) -> Result<()> {
            Ok(())
        }
        fn schedule_self_cleanup(&self, _install_dir: &Path) -> Result<()> {
            Ok(())
        }
        fn install_hid_driver(&self, _install_dir: &Path) -> Result<()> {
            *self.hid_driver_installed.lock().unwrap() = true;
            Ok(())
        }
        fn uninstall_hid_driver(&self, _install_dir: &Path) -> Result<bool> {
            *self.hid_driver_uninstalled.lock().unwrap() = true;
            Ok(true)
        }
    }

    #[test]
    fn install_and_uninstall_staging_in_temp_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("install");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("rhm-node.exe"), b"fake-node-binary").unwrap();
        fs::write(src_dir.join("tsfunnel.dll"), b"fake-tsfunnel-dll").unwrap();
        fs::write(src_dir.join("rhm-desktop.exe"), b"fake-desktop-binary").unwrap();

        let opts = InstallOptions {
            install_dir: dst_dir.clone(),
            add_to_path: true,
            create_shortcuts: true,
            autostart_tray: true,
            launch_after: false,
            install_hid_driver: false,
            source_dir: Some(src_dir),
            allow_download: false,
        };

        let hooks = MockHooks::default();
        let mut events = Vec::new();
        let res = run_install(&opts, &hooks, |ev| events.push(ev)).unwrap();

        assert!(!res.downloaded_from_release);
        assert!(res.added_to_path);
        assert!(res.created_shortcuts);
        assert!(res.registered_autostart);
        assert!(!res.installed_hid_driver);
        assert!(!*hooks.hid_driver_installed.lock().unwrap());
        assert!(dst_dir.join("rhm-node.exe").is_file());
        assert!(dst_dir.join("tsfunnel.dll").is_file());
        assert!(dst_dir.join("rhm-desktop.exe").is_file());
        assert!(dst_dir.join(MANIFEST_FILENAME).is_file());
        #[cfg(windows)]
        {
            let shim = dst_dir.join(CLI_SHIM_FILENAME);
            assert!(shim.is_file());
            assert!(res.installed_files.iter().any(|f| f == CLI_SHIM_FILENAME));
            let shim_text = fs::read_to_string(&shim).unwrap();
            assert!(shim_text.contains("@echo off"));
            assert!(shim_text.contains("\"%~dp0rhm-desktop.exe\" --cli %*"));
        }
        assert_eq!(events.last().unwrap().percent, 100);
        assert!(*hooks.shortcuts_created.lock().unwrap());
        assert!(*hooks.uninstaller_registered.lock().unwrap());
        assert_eq!(*hooks.autostart_state.lock().unwrap(), Some(true));

        // Detection should now find the installed manifest
        let detected = detect_existing_install(&dst_dir).expect("should detect install");
        assert_eq!(detected.version, APP_VERSION);
        assert_eq!(
            preferred_launch_executable(&dst_dir),
            dst_dir.join("rhm-desktop.exe")
        );

        // Now run uninstall and verify clean removal
        let mut un_events = Vec::new();
        let un_res = run_uninstall(&dst_dir, &hooks, |ev| un_events.push(ev)).unwrap();
        assert!(un_res.removed_from_path);
        assert!(un_res.removed_shortcuts);
        assert!(un_res.removed_registry);
        assert!(!un_res.removed_hid_driver);
        assert!(!*hooks.hid_driver_uninstalled.lock().unwrap());
        assert!(!dst_dir.join("rhm-node.exe").exists());
        assert!(!dst_dir.join("tsfunnel.dll").exists());
        assert!(!dst_dir.join("rhm-desktop.exe").exists());
        assert!(!dst_dir.join(MANIFEST_FILENAME).exists());
        #[cfg(windows)]
        {
            assert!(!dst_dir.join(CLI_SHIM_FILENAME).exists());
            assert!(un_res.removed_files.iter().any(|f| f == CLI_SHIM_FILENAME));
        }
        assert!(detect_existing_install(&dst_dir).is_none());
        assert!(*hooks.shortcuts_removed.lock().unwrap());
        assert!(*hooks.uninstaller_removed.lock().unwrap());
        assert_eq!(*hooks.autostart_state.lock().unwrap(), Some(false));
        assert_eq!(un_events.last().unwrap().percent, 100);
    }

    #[test]
    fn opt_in_hid_driver_installs_and_uninstalls_via_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("install");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("rhm-desktop.exe"), b"fake-desktop-binary").unwrap();
        fs::write(src_dir.join("rhm-input-broker.exe"), b"fake-broker-binary").unwrap();

        let opts = InstallOptions {
            install_dir: dst_dir.clone(),
            add_to_path: false,
            create_shortcuts: false,
            autostart_tray: false,
            launch_after: false,
            install_hid_driver: true,
            source_dir: Some(src_dir),
            allow_download: false,
        };

        let hooks = MockHooks::default();
        let res = run_install(&opts, &hooks, |_| {}).unwrap();
        assert!(res.installed_hid_driver);
        assert!(*hooks.hid_driver_installed.lock().unwrap());
        assert!(dst_dir.join("rhm-input-broker.exe").is_file());

        let detected = detect_existing_install(&dst_dir).expect("should detect manifest");
        assert!(detected.installed_hid_driver);

        let un_res = run_uninstall(&dst_dir, &hooks, |_| {}).unwrap();
        assert!(un_res.removed_hid_driver);
        assert!(*hooks.hid_driver_uninstalled.lock().unwrap());
        assert!(!dst_dir.join("rhm-input-broker.exe").exists());
    }

    #[test]
    fn offline_install_fails_cleanly_when_primary_binary_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("empty_src");
        let dst_dir = tmp.path().join("install");
        fs::create_dir_all(&src_dir).unwrap();

        let opts = InstallOptions {
            install_dir: dst_dir,
            add_to_path: false,
            create_shortcuts: false,
            autostart_tray: false,
            launch_after: false,
            install_hid_driver: false,
            source_dir: Some(src_dir),
            allow_download: false,
        };

        let hooks = MockHooks::default();
        let err = run_install(&opts, &hooks, |_| {}).unwrap_err();
        assert!(err.to_string().contains(PRIMARY_BINARY));
    }

    #[test]
    fn uninstall_removes_legacy_rhm_cmd_without_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let dst_dir = tmp.path().join("legacy_install");
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(dst_dir.join(PRIMARY_BINARY), b"fake-node").unwrap();
        fs::write(
            dst_dir.join(CLI_SHIM_FILENAME),
            "@echo off\r\n\"%~dp0rhm-node.exe\" %*\r\n",
        )
        .unwrap();

        let hooks = MockHooks::default();
        let un_res = run_uninstall(&dst_dir, &hooks, |_| {}).unwrap();
        assert!(!dst_dir.join(CLI_SHIM_FILENAME).exists());
        assert!(!dst_dir.join(PRIMARY_BINARY).exists());
        assert!(un_res.removed_files.iter().any(|f| f == CLI_SHIM_FILENAME));
    }

    #[test]
    fn sha256_known_vectors_and_gnu_checksum_parsing() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let zip_digest = sha256_hex(b"zip payload");
        let node_digest = sha256_hex(b"node payload");
        let contents = format!(
            "\u{feff}# generated checksums\r\n{zip_digest}  rhm-windows-x64.zip\r\n{node_digest} *rhm-node.exe\r\nnot-a-digest  junk.bin\r\n"
        );
        let sums = parse_sha256sums(&contents);
        assert_eq!(
            sums.get("rhm-windows-x64.zip").map(String::as_str),
            Some(zip_digest.as_str())
        );
        assert_eq!(
            sums.get("rhm-node.exe").map(String::as_str),
            Some(node_digest.as_str())
        );
        assert!(!sums.contains_key("junk.bin"));
        assert!(parse_sha256sums("").is_empty());
    }

    #[test]
    fn sha256sums_verification_fails_closed() {
        let payload = b"release payload";
        let digest = sha256_hex(payload);

        // Missing checksum manifest / no matching entry.
        let empty = BTreeMap::new();
        let err = verify_asset_checksum("rhm-windows-x64.zip", payload, &empty).unwrap_err();
        assert!(err.to_string().contains("does not list"));

        // Wrong digest.
        let mut mismatched = BTreeMap::new();
        mismatched.insert("rhm-windows-x64.zip".to_string(), "0".repeat(64));
        let err = verify_asset_checksum("rhm-windows-x64.zip", payload, &mismatched).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));

        // A checksum for a different asset must not satisfy the request.
        let mut other_asset = BTreeMap::new();
        other_asset.insert("other.zip".to_string(), digest.clone());
        assert!(verify_asset_checksum("rhm-windows-x64.zip", payload, &other_asset).is_err());

        // Exact (case-insensitive) digest passes.
        let mut verified = BTreeMap::new();
        verified.insert(
            "rhm-windows-x64.zip".to_string(),
            digest.to_ascii_uppercase(),
        );
        verify_asset_checksum("rhm-windows-x64.zip", payload, &verified).unwrap();
    }

    #[test]
    fn max_download_limit_is_150_mb_and_streamed_read_aborts() {
        assert_eq!(MAX_DOWNLOAD_BYTES, 150 * 1024 * 1024);

        let mut within = Cursor::new(vec![b'x'; 4096]);
        let body = read_limited(&mut within, 4096).unwrap();
        assert_eq!(body.len(), 4096);

        let mut over = Cursor::new(vec![b'x'; 4097]);
        let err = read_limited(&mut over, 4096).unwrap_err();
        assert!(err.to_string().contains("exceeds the 4096-byte limit"));

        // An endless stream must be aborted by the byte counter, not buffered.
        let mut endless = EndlessReader { served: 0 };
        let err = read_limited(&mut endless, 4096).unwrap_err();
        assert!(err.to_string().contains("exceeds the 4096-byte limit"));
        assert!(endless.served <= 4096 + DOWNLOAD_CHUNK_SIZE as u64);
    }

    #[test]
    fn uninstall_rejects_manifest_paths_outside_install_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let install_dir = tmp.path().join("install");
        fs::create_dir_all(&install_dir).unwrap();
        fs::write(install_dir.join(PRIMARY_BINARY), b"fake-node").unwrap();

        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, b"must survive").unwrap();
        let nested_outside = tmp.path().join("nested-outside.txt");
        fs::write(&nested_outside, b"must survive too").unwrap();
        fs::create_dir_all(install_dir.join("subdir")).unwrap();
        fs::write(
            install_dir.join("subdir").join("legit.txt"),
            b"must survive",
        )
        .unwrap();

        let manifest = InstallManifest {
            app_name: APP_NAME.to_string(),
            version: APP_VERSION.to_string(),
            install_dir: install_dir.display().to_string(),
            installed_files: vec![
                PRIMARY_BINARY.to_string(),
                "../outside.txt".to_string(),
                outside.display().to_string(),
                "subdir/../nested-outside.txt".to_string(),
                "subdir/legit.txt".to_string(),
            ],
            added_to_path: false,
            created_shortcuts: false,
            registered_autostart: false,
            installed_hid_driver: false,
        };
        fs::write(
            install_dir.join(MANIFEST_FILENAME),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let hooks = MockHooks::default();
        let result = run_uninstall(&install_dir, &hooks, |_| {}).unwrap();

        assert!(outside.is_file(), "manifest traversal deleted outside file");
        assert!(
            nested_outside.is_file(),
            "manifest traversal deleted sibling file"
        );
        assert!(
            install_dir.join("subdir").join("legit.txt").is_file(),
            "nested manifest path outside the directory itself was followed"
        );
        assert!(!install_dir.join(PRIMARY_BINARY).exists());
        assert!(!result
            .removed_files
            .iter()
            .any(|name| name.contains("..") || name.contains('/') || name.contains('\\')));
    }

    #[test]
    fn manifest_file_name_validation_rejects_traversal_and_absolute_paths() {
        for safe in ["rhm-node.exe", "rhm.cmd", ".rhm-install-manifest.json"] {
            assert!(
                is_safe_installed_file_name(safe),
                "rejected safe name {safe:?}"
            );
        }
        for unsafe_name in [
            "",
            ".",
            "..",
            "../outside.txt",
            r"..\outside.txt",
            "subdir/file.txt",
            r"subdir\file.txt",
            r"C:\Windows\System32\evil.dll",
            r"\\server\share\evil.dll",
            "file.txt:stream",
            "nul\0byte",
        ] {
            assert!(
                !is_safe_installed_file_name(unsafe_name),
                "accepted unsafe manifest name {unsafe_name:?}"
            );
        }
    }

    #[test]
    fn zip_entry_extraction_enforces_cap_and_removes_partial_output() {
        assert_eq!(MAX_EXTRACTED_ENTRY_BYTES, 200 * 1024 * 1024);

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("payload.bin");

        let err = extract_zip_entry_limited(Cursor::new(vec![b'x'; 64]), &dst, 16).unwrap_err();
        assert!(err.to_string().contains("exceeds the 16-byte limit"));
        assert!(!dst.exists(), "oversized ZIP entry left a partial file");

        let copied = extract_zip_entry_limited(Cursor::new(vec![b'y'; 16]), &dst, 16).unwrap();
        assert_eq!(copied, 16);
        assert_eq!(fs::read(dst).unwrap(), vec![b'y'; 16]);
    }

    #[test]
    fn windows_release_asset_selection_matches_cpu_architecture() {
        let assets = vec![
            GithubAsset {
                name: "RemoteHarnessMCP-Windows-arm64.zip".to_string(),
                browser_download_url: "https://example.test/arm64.zip".to_string(),
            },
            GithubAsset {
                name: "RemoteHarnessMCP-Windows-x64.zip".to_string(),
                browser_download_url: "https://example.test/x64.zip".to_string(),
            },
            GithubAsset {
                name: "RemoteHarnessMCP-Windows-x86.zip".to_string(),
                browser_download_url: "https://example.test/x86.zip".to_string(),
            },
        ];

        assert_eq!(
            select_windows_release_asset(&assets, "x86_64").map(|a| a.name.as_str()),
            Some("RemoteHarnessMCP-Windows-x64.zip")
        );
        assert_eq!(
            select_windows_release_asset(&assets, "aarch64").map(|a| a.name.as_str()),
            Some("RemoteHarnessMCP-Windows-arm64.zip")
        );
        assert_eq!(
            select_windows_release_asset(&assets, "x86").map(|a| a.name.as_str()),
            Some("RemoteHarnessMCP-Windows-x86.zip")
        );

        let alt_assets = vec![
            GithubAsset {
                name: "rhm-windows-aarch64.zip".to_string(),
                browser_download_url: "https://example.test/aarch64.zip".to_string(),
            },
            GithubAsset {
                name: "rhm-windows-x86_64.zip".to_string(),
                browser_download_url: "https://example.test/x86_64.zip".to_string(),
            },
        ];
        assert_eq!(
            select_windows_release_asset(&alt_assets, "x86_64").map(|a| a.name.as_str()),
            Some("rhm-windows-x86_64.zip")
        );
        assert_eq!(
            select_windows_release_asset(&alt_assets, "aarch64").map(|a| a.name.as_str()),
            Some("rhm-windows-aarch64.zip")
        );
        // `x86` must never match `x86_64` when no `x86`/`i686` asset exists.
        assert!(select_windows_release_asset(&alt_assets, "x86").is_none());

        let amd64_only = vec![GithubAsset {
            name: "rhm-windows-amd64.zip".to_string(),
            browser_download_url: "https://example.test/amd64.zip".to_string(),
        }];
        assert_eq!(
            select_windows_release_asset(&amd64_only, "x86_64").map(|a| a.name.as_str()),
            Some("rhm-windows-amd64.zip")
        );
        assert!(select_windows_release_asset(&amd64_only, "aarch64").is_none());
    }

    struct EndlessReader {
        served: u64,
    }

    impl Read for EndlessReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len().min(1024);
            for byte in &mut buf[..len] {
                *byte = b'x';
            }
            self.served += len as u64;
            Ok(len)
        }
    }
}
