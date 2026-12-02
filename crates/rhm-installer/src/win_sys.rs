#![cfg(windows)]

use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, KEY_WRITE, REG_EXPAND_SZ};
use winreg::{RegKey, RegValue};

use crate::config::{APP_KEY, APP_NAME, PUBLISHER, UNINSTALLER_FILENAME};
use crate::engine::{preferred_launch_executable, SystemHooks};
use crate::path_env::{add_to_path, remove_from_path};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\RemoteHarnessMCP";

#[derive(Debug, Default, Clone, Copy)]
pub struct RealSystemHooks;

impl SystemHooks for RealSystemHooks {
    fn add_user_path(&self, dir: &Path) -> Result<bool> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let env_key = match hkcu.open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE) {
            Ok(k) => k,
            Err(_) => {
                hkcu.create_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
                    .context("Failed to open HKCU\\Environment")?
                    .0
            }
        };
        let current: String = env_key.get_value("Path").unwrap_or_default();
        let target = dir.to_string_lossy();
        let (updated, changed) = add_to_path(&current, &target);
        if changed {
            set_expand_sz(&env_key, "Path", &updated)?;
            broadcast_environment_change();
        }
        Ok(changed)
    }

    fn remove_user_path(&self, dir: &Path) -> Result<bool> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok(env_key) = hkcu.open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE) else {
            return Ok(false);
        };
        let current: String = env_key.get_value("Path").unwrap_or_default();
        let target = dir.to_string_lossy();
        let (updated, changed) = remove_from_path(&current, &target);
        if changed {
            set_expand_sz(&env_key, "Path", &updated)?;
            broadcast_environment_change();
        }
        Ok(changed)
    }

    fn create_shortcuts(&self, install_dir: &Path, launch_exe: &Path) -> Result<()> {
        let start_menu_dir = start_menu_folder()?;
        fs::create_dir_all(&start_menu_dir)?;

        let app_lnk = start_menu_dir.join(format!("{APP_NAME}.lnk"));
        create_lnk(
            &app_lnk,
            launch_exe,
            "",
            install_dir,
            "Launch Remote Harness MCP",
        )?;

        let uninstaller_exe = install_dir.join(UNINSTALLER_FILENAME);
        if uninstaller_exe.is_file() {
            let uninstall_lnk = start_menu_dir.join(format!("Uninstall {APP_NAME}.lnk"));
            create_lnk(
                &uninstall_lnk,
                &uninstaller_exe,
                "--uninstall",
                install_dir,
                "Uninstall Remote Harness MCP",
            )?;
        }

        if let Some(desktop) = desktop_folder() {
            let desktop_lnk = desktop.join(format!("{APP_NAME}.lnk"));
            create_lnk(
                &desktop_lnk,
                launch_exe,
                "",
                install_dir,
                "Launch Remote Harness MCP",
            )?;
        }

        Ok(())
    }

    fn remove_shortcuts(&self) -> Result<()> {
        if let Ok(start_menu_dir) = start_menu_folder() {
            if start_menu_dir.exists() {
                let _ = fs::remove_dir_all(&start_menu_dir);
            }
        }
        if let Some(desktop) = desktop_folder() {
            let desktop_lnk = desktop.join(format!("{APP_NAME}.lnk"));
            if desktop_lnk.exists() {
                let _ = fs::remove_file(&desktop_lnk);
            }
        }
        Ok(())
    }

    fn set_autostart(&self, enabled: bool, launch_exe: &Path) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if !enabled {
            if let Ok(run_key) = hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_SET_VALUE) {
                let _ = run_key.delete_value(APP_KEY);
            }
            return Ok(());
        }
        let run_key = match hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_SET_VALUE) {
            Ok(k) => k,
            Err(_) => {
                hkcu.create_subkey_with_flags(RUN_SUBKEY, KEY_SET_VALUE)
                    .context("Failed to open HKCU Run key")?
                    .0
            }
        };
        let value = format!("\"{}\"", launch_exe.display());
        run_key
            .set_value(APP_KEY, &value)
            .context("Failed to write autostart registry value")?;
        Ok(())
    }

    fn register_uninstaller(
        &self,
        install_dir: &Path,
        uninstaller_exe: &Path,
        version: &str,
        estimated_kb: u32,
    ) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu
            .create_subkey_with_flags(UNINSTALL_SUBKEY, KEY_READ | KEY_WRITE)
            .context("Failed to create Uninstall registry key")?;

        let uninstall_cmd = format!("\"{}\" --uninstall", uninstaller_exe.display());
        let quiet_cmd = format!("\"{}\" --uninstall --silent", uninstaller_exe.display());
        let icon = format!("{},0", uninstaller_exe.display());

        key.set_value("DisplayName", &APP_NAME)?;
        key.set_value("DisplayVersion", &version)?;
        key.set_value("Publisher", &PUBLISHER)?;
        key.set_value("InstallLocation", &install_dir.display().to_string())?;
        key.set_value("DisplayIcon", &icon)?;
        key.set_value("UninstallString", &uninstall_cmd)?;
        key.set_value("QuietUninstallString", &quiet_cmd)?;
        key.set_value("NoModify", &1u32)?;
        key.set_value("NoRepair", &0u32)?;
        key.set_value("EstimatedSize", &estimated_kb)?;
        Ok(())
    }

    fn unregister_uninstaller(&self) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let _ = hkcu.delete_subkey_all(UNINSTALL_SUBKEY);
        Ok(())
    }

    fn stop_running_processes(&self) -> Result<()> {
        for image in ["rhm-desktop.exe", "rhm-node.exe"] {
            let _ = Command::new("taskkill")
                .args(["/IM", image, "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        Ok(())
    }

    fn launch_installed_app(&self, install_dir: &Path) -> Result<()> {
        let exe = preferred_launch_executable(install_dir);
        if exe.is_file() {
            Command::new(&exe)
                .current_dir(install_dir)
                .spawn()
                .with_context(|| format!("Failed to launch {}", exe.display()))?;
        }
        Ok(())
    }

    fn schedule_self_cleanup(&self, install_dir: &Path) -> Result<()> {
        let uninstaller = install_dir.join(UNINSTALLER_FILENAME);
        let cmd_script = format!(
            "ping 127.0.0.1 -n 3 > nul & del /f /q \"{}\" & rmdir \"{}\"",
            uninstaller.display(),
            install_dir.display()
        );
        let _ = Command::new("cmd")
            .args(["/C", &cmd_script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        Ok(())
    }
}

/// Returns true when the current process is running at Windows Low Integrity Level (S-1-16-4096),
/// which blocks writes to Medium Integrity directories (%LOCALAPPDATA%, Desktop, Start Menu) and HKCU keys.
pub fn is_low_integrity_process() -> bool {
    let Ok(output) = Command::new("whoami")
        .args(["/groups"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).contains("S-1-16-4096")
}

/// Reads the registered install location from the Windows Uninstall registry key, if present.
pub fn registered_install_location() -> Option<PathBuf> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu.open_subkey(UNINSTALL_SUBKEY).ok()?;
    let loc: String = key.get_value("InstallLocation").ok()?;
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn start_menu_folder() -> Result<PathBuf> {
    let appdata = std::env::var("APPDATA").context("APPDATA is not set")?;
    Ok(PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join(APP_NAME))
}

fn desktop_folder() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .ok()
        .map(|p| PathBuf::from(p).join("Desktop"))
        .filter(|p| p.is_dir())
}

fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

fn create_lnk(
    lnk_path: &Path,
    target: &Path,
    arguments: &str,
    working_dir: &Path,
    description: &str,
) -> Result<()> {
    let target_str = target.display().to_string();
    let icon_location = format!("{target_str},0");
    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut('{}'); \
         $s.TargetPath = '{}'; \
         $s.Arguments = '{}'; \
         $s.WorkingDirectory = '{}'; \
         $s.Description = '{}'; \
         $s.IconLocation = '{}'; \
         $s.Save()",
        ps_escape(&lnk_path.display().to_string()),
        ps_escape(&target_str),
        ps_escape(arguments),
        ps_escape(&working_dir.display().to_string()),
        ps_escape(description),
        ps_escape(&icon_location),
    );

    let status = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("Failed to run PowerShell to create shortcut")?;

    if !status.success() {
        anyhow::bail!(
            "PowerShell shortcut creation failed for {}",
            lnk_path.display()
        );
    }
    Ok(())
}

fn set_expand_sz(key: &RegKey, name: &str, value: &str) -> Result<()> {
    let wide: Vec<u16> = OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let bytes: Vec<u8> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
    let reg_val = RegValue {
        bytes,
        vtype: REG_EXPAND_SZ,
    };
    key.set_raw_value(name, &reg_val)
        .context("Failed to write REG_EXPAND_SZ Path value")
}

fn broadcast_environment_change() {
    let env_wide: Vec<u16> = OsStr::new("Environment")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_wide.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            std::ptr::null_mut(),
        );
    }
}
