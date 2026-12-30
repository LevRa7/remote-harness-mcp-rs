#![cfg(windows)]

use std::env;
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
        let taskkill = system32_path("taskkill.exe");
        for image in ["rhm-desktop.exe", "rhm-node.exe"] {
            let _ = Command::new(&taskkill)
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
        let script = self_cleanup_script(install_dir);
        let encoded = encode_powershell_command(&script);
        let _ = Command::new(powershell_exe())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &encoded,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        Ok(())
    }

    fn install_hid_driver(&self, install_dir: &Path) -> Result<()> {
        let broker_exe = install_dir.join("rhm-input-broker.exe");
        let driver_inf = install_dir.join("driver").join("rhm-vhid.inf");
        let script = build_hid_install_script(&broker_exe, &driver_inf);
        run_elevated_powershell(&script).context(
            "Failed to install HID peripheral driver & broker service (UAC may have been declined)",
        )
    }

    fn uninstall_hid_driver(&self, install_dir: &Path) -> Result<bool> {
        let driver_inf = install_dir.join("driver").join("rhm-vhid.inf");
        let script = build_hid_uninstall_script(&driver_inf);
        run_elevated_powershell(&script).context(
            "Failed to remove HID peripheral driver & broker service (UAC may have been declined)",
        )?;
        Ok(true)
    }
}

/// Build a PowerShell script (executed elevated via UAC) that registers the
/// `RhmInputBroker` Windows service and installs `rhm-vhid.inf` via `pnputil`
/// when present.
fn build_hid_install_script(broker_exe: &Path, driver_inf: &Path) -> String {
    let broker_q = ps_single_quote(&broker_exe.display().to_string());
    let inf_q = ps_single_quote(&driver_inf.display().to_string());
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         if (Test-Path -LiteralPath {inf_q}) {{\n\
           & pnputil.exe /add-driver {inf_q} /install | Out-Null\n\
         }}\n\
         if (Test-Path -LiteralPath {broker_q}) {{\n\
           $svc = Get-Service -Name 'RhmInputBroker' -ErrorAction SilentlyContinue\n\
           if ($svc) {{\n\
             Stop-Service -Name 'RhmInputBroker' -Force -ErrorAction SilentlyContinue\n\
             & sc.exe delete RhmInputBroker | Out-Null\n\
             Start-Sleep -Milliseconds 500\n\
           }}\n\
           $binArg = '\"' + {broker_q} + '\"'\n\
           & sc.exe create RhmInputBroker binPath= $binArg start= auto DisplayName= 'Remote Harness MCP Input Broker' | Out-Null\n\
           & sc.exe start RhmInputBroker | Out-Null\n\
         }}\n"
    )
}

/// Build an elevated PowerShell script that stops/removes `RhmInputBroker` and
/// removes any staged `rhm-vhid` OEM INF from the driver store.
fn build_hid_uninstall_script(driver_inf: &Path) -> String {
    let inf_q = ps_single_quote(&driver_inf.display().to_string());
    format!(
        "$ErrorActionPreference = 'SilentlyContinue'\n\
         Stop-Service -Name 'RhmInputBroker' -Force\n\
         & sc.exe delete RhmInputBroker | Out-Null\n\
         if (Test-Path -LiteralPath {inf_q}) {{\n\
           & pnputil.exe /delete-driver {inf_q} /uninstall /force | Out-Null\n\
         }}\n"
    )
}

/// Launch an elevated PowerShell process via UAC (`Start-Process -Verb RunAs -Wait`)
/// using `-EncodedCommand` so no paths are shell-interpolated.
fn run_elevated_powershell(inner_script: &str) -> Result<()> {
    let inner_encoded = encode_powershell_command(inner_script);
    let wrapper = format!(
        "$p = Start-Process -FilePath {} -Verb RunAs -Wait -PassThru -WindowStyle Hidden \
         -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-EncodedCommand','{inner_encoded}')\n\
         exit $p.ExitCode\n",
        ps_single_quote(&powershell_exe().display().to_string()),
    );
    let wrapper_encoded = encode_powershell_command(&wrapper);
    let status = Command::new(powershell_exe())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &wrapper_encoded,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("Failed to launch elevated PowerShell helper")?;
    if !status.success() {
        anyhow::bail!(
            "Elevated driver setup exited with status {}",
            status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

/// Build a self-deletion PowerShell script for `install_dir`.
///
/// Paths are embedded as single-quoted PowerShell literals (with embedded `'`
/// doubled) so spaces, `&`, `$`, backticks and other shell metacharacters are
/// inert. The script is launched with `-EncodedCommand`, never `cmd /C`.
fn self_cleanup_script(install_dir: &Path) -> String {
    let uninstaller = install_dir.join(UNINSTALLER_FILENAME);
    format!(
        "Start-Sleep -Seconds 2\n\
         Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue\n\
         try {{ [System.IO.Directory]::Delete({}, $false) }} catch {{}}\n",
        ps_single_quote(&uninstaller.display().to_string()),
        ps_single_quote(&install_dir.display().to_string()),
    )
}

/// Encode a PowerShell script the way `powershell.exe -EncodedCommand` expects:
/// UTF-16LE bytes encoded as standard base64.
fn encode_powershell_command(script: &str) -> String {
    let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64_encode(&utf16le)
}

/// Minimal standard (RFC 4648) base64 encoder.
///
/// `rhm-installer` deliberately keeps its dependency tree small and does not
/// otherwise need a base64 crate.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        encoded.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        encoded.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() >= 2 {
            encoded.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
        if chunk.len() == 3 {
            encoded.push(ALPHABET[(triple & 0x3f) as usize] as char);
        } else {
            encoded.push('=');
        }
    }
    encoded
}

/// Quote a value as a PowerShell single-quoted string literal.
fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `%SystemRoot%`, falling back to the conventional Windows installation path.
fn system_root() -> PathBuf {
    env::var_os("SystemRoot")
        .or_else(|| env::var_os("SYSTEMROOT"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// Resolve a binary under `%SystemRoot%\System32`, never through `PATH`.
fn system32_path(binary: &str) -> PathBuf {
    system_root().join("System32").join(binary)
}

/// Absolute path to the in-box Windows PowerShell executable.
fn powershell_exe() -> PathBuf {
    system_root()
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

/// Returns true when the current process is running at Windows Low Integrity Level (S-1-16-4096),
/// which blocks writes to Medium Integrity directories (%LOCALAPPDATA%, Desktop, Start Menu) and HKCU keys.
pub fn is_low_integrity_process() -> bool {
    let Ok(output) = Command::new(system32_path("whoami.exe"))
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
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\0' | '\r' | '\n') {
            continue;
        }
        // PowerShell treats ASCII ' and Unicode single quotes U+2018..=U+201B
        // as single-quoted string delimiters; double all five.
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(ch);
        }
        out.push(ch);
    }
    out
}

fn create_lnk_script(
    lnk_path: &Path,
    target: &Path,
    arguments: &str,
    working_dir: &Path,
    description: &str,
) -> String {
    let target_str = target.display().to_string();
    let icon_location = format!("{target_str},0");
    format!(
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
    )
}

fn create_lnk(
    lnk_path: &Path,
    target: &Path,
    arguments: &str,
    working_dir: &Path,
    description: &str,
) -> Result<()> {
    let script = create_lnk_script(lnk_path, target, arguments, working_dir, description);
    let encoded = encode_powershell_command(&script);

    let status = Command::new(powershell_exe())
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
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

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_encoded_command(encoded: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bytes = Vec::new();
        let mut buffer = 0u32;
        let mut bits = 0u32;
        for byte in encoded.bytes() {
            if byte == b'=' {
                break;
            }
            let value = ALPHABET
                .iter()
                .position(|candidate| *candidate == byte)
                .expect("valid base64 character") as u32;
            buffer = (buffer << 6) | value;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                bytes.push((buffer >> bits) as u8);
                buffer &= (1 << bits) - 1;
            }
        }
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16(&units).expect("valid UTF-16")
    }

    #[test]
    fn base64_encoder_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn powershell_encoded_command_is_utf16le_base64() {
        assert_eq!(encode_powershell_command("A"), "QQA=");
        assert_eq!(encode_powershell_command("AB"), "QQBCAA==");
        assert_eq!(decode_encoded_command("QQBCAA=="), "AB");
    }

    #[test]
    fn cleanup_script_uses_literal_single_quoted_paths() {
        let script = self_cleanup_script(Path::new(r"C:\Temp\it's a trap & $(calc)"));
        assert!(script.contains(&format!(
            "Remove-Item -LiteralPath 'C:\\Temp\\it''s a trap & $(calc)\\{UNINSTALLER_FILENAME}'"
        )));
        assert!(script.contains(
            "try { [System.IO.Directory]::Delete('C:\\Temp\\it''s a trap & $(calc)', $false) } catch {}"
        ));
        assert!(!script.contains("-Recurse"));
        assert!(!script.contains("cmd /C"));
        assert!(!script.contains("ping 127.0.0.1"));
    }

    #[test]
    fn system_binaries_are_resolved_beneath_system32() {
        let taskkill = system32_path("taskkill.exe");
        let whoami = system32_path("whoami.exe");
        assert!(taskkill.is_absolute());
        assert!(whoami.is_absolute());
        assert!(taskkill.ends_with(Path::new("System32").join("taskkill.exe")));
        assert!(whoami.ends_with(Path::new("System32").join("whoami.exe")));
        assert!(powershell_exe().ends_with(
            Path::new("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        ));
    }

    #[test]
    fn create_lnk_script_encodes_cleanly_for_encoded_command() {
        let script = create_lnk_script(
            Path::new(r"C:\Users\Alice\Desktop\O'Brien App.lnk"),
            Path::new(r"C:\Program Files\RHM\rhm-desktop.exe"),
            "--minimized",
            Path::new(r"C:\Program Files\RHM"),
            "Launch Remote Harness MCP",
        );
        let encoded = encode_powershell_command(&script);
        let decoded = decode_encoded_command(&encoded);
        assert_eq!(decoded, script);
        assert!(decoded.contains("O''Brien App.lnk"));
        assert!(decoded.contains("$s.Save()"));
        assert_eq!(
            ps_escape("a'b\u{2018}c\u{2019}d\u{201A}e\u{201B}\r\n\0"),
            "a''b\u{2018}\u{2018}c\u{2019}\u{2019}d\u{201A}\u{201A}e\u{201B}\u{201B}"
        );
    }
}
