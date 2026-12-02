use std::fs;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{
    build_install_plan, build_uninstall_plan, detect_existing_install, InstallManifest,
    InstallOptions, APP_NAME, APP_VERSION, CLI_SHIM_FILENAME, GITHUB_REPO, MANIFEST_FILENAME,
    OPTIONAL_BINARIES, PRIMARY_BINARY, UNINSTALLER_FILENAME,
};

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
    pub downloaded_from_release: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallResult {
    pub install_dir: String,
    pub removed_files: Vec<String>,
    pub removed_from_path: bool,
    pub removed_shortcuts: bool,
    pub removed_registry: bool,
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

    // Write Windows console shim (`rhm.cmd`) so `rhm <subcommand>` works in PATH
    #[cfg(windows)]
    {
        let shim_dest = options.install_dir.join(CLI_SHIM_FILENAME);
        let shim_content = "@echo off\r\n\"%~dp0rhm-node.exe\" %*\r\n";
        fs::write(&shim_dest, shim_content)
            .with_context(|| permission_hint(format!("Failed to write {}", shim_dest.display())))?;
        if !installed_files
            .iter()
            .any(|f| f.eq_ignore_ascii_case(CLI_SHIM_FILENAME))
        {
            installed_files.push(CLI_SHIM_FILENAME.to_string());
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

    // Step 5: Register Uninstaller, Autostart & Manifest
    emit(
        &mut on_progress,
        "register",
        "Registering Windows Uninstaller & Tray autostart",
        StepStatus::Running,
        92,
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

    // Step 2: Remove shortcuts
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
        MANIFEST_FILENAME.to_string(),
        UNINSTALLER_FILENAME.to_string(),
    ];
    for opt in OPTIONAL_BINARIES {
        candidates.push((*opt).to_string());
    }
    if let Some(existing) = detect_existing_install(install_dir) {
        for f in existing.installed_files {
            if !candidates.contains(&f) {
                candidates.push(f);
            }
        }
    }

    let mut needs_self_cleanup = false;
    for name in candidates {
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
                "{base} (installer is running at Windows Low Integrity Level вЂ” copy it to Downloads or run `icacls <installer.exe> /setintegritylevel Medium`)"
            );
        }
    }
    base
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
        let Some(file_name) = Path::new(file.name())
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
        else {
            continue;
        };
        if allowed.iter().any(|a| a.eq_ignore_ascii_case(&file_name)) {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)?;
            let dst = install_dir.join(&file_name);
            let mut out = fs::File::create(&dst)
                .with_context(|| permission_hint(format!("Failed to write {}", dst.display())))?;
            io::copy(&mut Cursor::new(buf), &mut out)?;
            installed.push(file_name);
        }
    }
    Ok(installed)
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

    // Prefer a Windows zip bundle, else direct rhm-node.exe asset
    let asset = release
        .assets
        .iter()
        .find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.contains("windows") && lower.ends_with(".zip")
        })
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(PRIMARY_BINARY))
        })
        .context("No Windows binary asset found in the latest GitHub Release")?;

    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .with_context(|| format!("Failed to download {}", asset.name))?
        .error_for_status()?
        .bytes()?;

    let mut installed = Vec::new();
    if asset.name.to_ascii_lowercase().ends_with(".zip") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
        let mut allowed = vec![PRIMARY_BINARY];
        allowed.extend_from_slice(OPTIONAL_BINARIES);

        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let Some(file_name) = Path::new(file.name())
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
            else {
                continue;
            };
            if allowed.iter().any(|a| a.eq_ignore_ascii_case(&file_name)) {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)?;
                let dst = install_dir.join(&file_name);
                let mut out = fs::File::create(&dst)?;
                io::copy(&mut Cursor::new(buf), &mut out)?;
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
            assert!(shim_text.contains("\"%~dp0rhm-node.exe\" %*"));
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
            source_dir: Some(src_dir),
            allow_download: false,
        };

        let hooks = MockHooks::default();
        let err = run_install(&opts, &hooks, |_| {}).unwrap_err();
        assert!(err.to_string().contains("rhm-node.exe"));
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
}
