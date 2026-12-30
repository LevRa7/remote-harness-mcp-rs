#[cfg(any(windows, test))]
use std::path::PathBuf;
#[cfg(any(windows, test))]
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use crate::cli::Cli;

#[cfg(windows)]
fn installer_webview2_data_dir() -> Option<PathBuf> {
    installer_webview2_data_dir_from(
        std::env::var_os("LOCALAPPDATA").as_deref(),
        std::env::var_os("APPDATA").as_deref(),
    )
}

#[cfg(any(windows, test))]
fn installer_webview2_data_dir_from(
    local_app_data: Option<&std::ffi::OsStr>,
    app_data: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    local_app_data
        .filter(|v| !v.is_empty())
        .or_else(|| app_data.filter(|v| !v.is_empty()))
        .map(|base| {
            PathBuf::from(base)
                .join("RemoteHarnessMCP")
                .join("InstallerWebView2")
        })
}

/// Allow only `about:blank` or a single app-initiated `data:text/html` load
/// used by Windows WebView2's `NavigateToString` (`with_html`); block all
/// external, `file://`, `javascript:`, and subsequent `data:` navigations.
#[cfg(any(windows, test))]
fn is_allowed_installer_navigation(url: &str, allow_initial_html: &AtomicBool) -> bool {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return true;
    }
    trimmed
        .get(..14)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:text/html"))
        && allow_initial_html.swap(false, Ordering::AcqRel)
}

fn resolve_lang(env_override: Option<&str>, windows_lang_id: Option<u16>) -> &'static str {
    if let Some(raw) = env_override {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.starts_with("ru") {
            return "ru";
        }
        if lower.starts_with("en") {
            return "en";
        }
    }
    if let Some(lang_id) = windows_lang_id {
        if (lang_id & 0x03ff) == 0x19 {
            return "ru";
        }
    }
    "en"
}

/// Detects initial UI language (`"ru"` or `"en"`).
/// Respects `RHM_LANG` environment variable override when set, otherwise queries
/// Windows `GetUserDefaultUILanguage()` (primary language ID `0x19` = Russian).
pub fn detect_initial_lang() -> &'static str {
    let env_val = std::env::var("RHM_LANG").ok();
    #[cfg(windows)]
    let win_lang_id = {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        Some(unsafe { GetUserDefaultUILanguage() })
    };
    #[cfg(not(windows))]
    let win_lang_id: Option<u16> = None;

    resolve_lang(env_val.as_deref(), win_lang_id)
}

#[cfg(windows)]
pub fn run_gui(cli: Cli) -> Result<()> {
    win_gui::launch(cli)
}

#[cfg(not(windows))]
pub fn run_gui(_cli: Cli) -> Result<()> {
    anyhow::bail!(
        "The native GUI installer requires Windows (WebView2). Run with --silent on non-Windows hosts or build on Windows."
    );
}

#[cfg(windows)]
mod win_gui {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;

    use anyhow::Result;
    use serde::{Deserialize, Serialize};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::windows::{IconExtWindows, WindowExtWindows};
    use tao::window::{Icon, WindowBuilder};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND,
    };
    use wry::WebViewBuilder;

    use crate::cli::Cli;
    use crate::config::{
        default_install_dir, detect_existing_install, InstallOptions, APP_NAME, APP_VERSION,
    };
    use crate::engine::{
        default_hooks, run_install, run_uninstall, InstallResult, ProgressEvent, UninstallResult,
    };
    use crate::win_sys::registered_install_location;

    const INDEX_HTML: &str = include_str!("../assets/index.html");

    #[derive(Debug)]
    enum UserEvent {
        EvalJs(String),
        CloseWindow,
        MinimizeWindow,
        DragWindow,
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    enum IpcCommand {
        Init,
        WindowClose,
        WindowMinimize,
        WindowDrag,
        BrowseDir {
            current: String,
            #[serde(default)]
            lang: Option<String>,
        },
        StartInstall {
            install_dir: String,
            add_to_path: bool,
            create_shortcuts: bool,
            autostart_tray: bool,
            launch_after: bool,
            #[serde(default)]
            install_hid_driver: bool,
        },
        StartUninstall {
            install_dir: String,
        },
        LaunchApp {
            install_dir: String,
        },
    }

    #[derive(Debug, Serialize)]
    struct InitPayload {
        version: String,
        default_dir: String,
        existing_installed: bool,
        existing_version: Option<String>,
        existing_dir: Option<String>,
        uninstall_mode: bool,
        add_to_path: bool,
        create_shortcuts: bool,
        autostart_tray: bool,
        launch_after: bool,
        install_hid_driver: bool,
        #[serde(rename = "initialLang")]
        initial_lang: String,
    }

    #[derive(Debug, Serialize)]
    struct CompletePayload<T> {
        ok: bool,
        data: Option<T>,
        error: Option<String>,
    }

    pub fn launch(cli: Cli) -> Result<()> {
        let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
        let proxy = event_loop.create_proxy();

        let window_title = if super::detect_initial_lang() == "ru" {
            format!("{APP_NAME} — Установка")
        } else {
            format!("{APP_NAME} Setup")
        };

        let window_icon = Icon::from_resource(1, None).ok();
        let window = WindowBuilder::new()
            .with_title(window_title)
            .with_inner_size(LogicalSize::new(720.0, 520.0))
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(false)
            .with_window_icon(window_icon)
            .build(&event_loop)?;

        // Apply Windows 11 dark mode & rounded corners on the frameless window
        unsafe {
            let hwnd = window.hwnd() as isize;
            let dark: u32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd as _,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                &dark as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
            let corner: u32 = DWMWCP_ROUND as u32;
            let _ = DwmSetWindowAttribute(
                hwnd as _,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &corner as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
        }

        let cli_shared = cli.clone();
        let ipc_proxy = proxy.clone();
        let mut web_context = {
            let data_dir = super::installer_webview2_data_dir();
            if let Some(ref dir) = data_dir {
                let _ = std::fs::create_dir_all(dir);
            }
            wry::WebContext::new(data_dir)
        };
        let allow_initial_html = Arc::new(AtomicBool::new(true));
        let nav_allow_html = Arc::clone(&allow_initial_html);

        let webview = WebViewBuilder::with_web_context(&mut web_context)
            .with_background_color((14, 20, 20, 255))
            .with_devtools(cfg!(debug_assertions))
            .with_html(INDEX_HTML)
            .with_navigation_handler(move |url| {
                super::is_allowed_installer_navigation(&url, &nav_allow_html)
            })
            .with_new_window_req_handler(|_| false)
            .with_drag_drop_handler(|_| true)
            .with_ipc_handler(move |req| {
                let body = req.body();
                let Ok(cmd) = serde_json::from_str::<IpcCommand>(body) else {
                    return;
                };
                handle_ipc(cmd, &cli_shared, &ipc_proxy);
            })
            .build(&window)?;

        event_loop.run(move |event, _, control_flow| {
            *control_flow = ControlFlow::Wait;

            match event {
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                } => {
                    *control_flow = ControlFlow::Exit;
                }
                Event::UserEvent(UserEvent::EvalJs(script)) => {
                    let _ = webview.evaluate_script(&script);
                }
                Event::UserEvent(UserEvent::CloseWindow) => {
                    *control_flow = ControlFlow::Exit;
                }
                Event::UserEvent(UserEvent::MinimizeWindow) => {
                    window.set_minimized(true);
                }
                Event::UserEvent(UserEvent::DragWindow) => {
                    let _ = window.drag_window();
                }
                _ => {}
            }
        });
    }

    fn handle_ipc(cmd: IpcCommand, cli: &Cli, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
        match cmd {
            IpcCommand::Init => {
                let default_dir = cli
                    .install_dir
                    .clone()
                    .or_else(registered_install_location)
                    .unwrap_or_else(default_install_dir);

                let existing = detect_existing_install(&default_dir);
                let payload = InitPayload {
                    version: APP_VERSION.to_string(),
                    default_dir: default_dir.display().to_string(),
                    existing_installed: existing.is_some(),
                    existing_version: existing.as_ref().map(|e| e.version.clone()),
                    existing_dir: existing
                        .as_ref()
                        .map(|e| e.install_dir.display().to_string()),
                    uninstall_mode: cli.uninstall,
                    add_to_path: !cli.no_path,
                    create_shortcuts: !cli.no_shortcuts,
                    autostart_tray: !cli.no_autostart,
                    launch_after: !cli.no_launch,
                    install_hid_driver: cli.install_hid_driver,
                    initial_lang: super::detect_initial_lang().to_string(),
                };
                if let Ok(json) = serde_json::to_string(&payload) {
                    let _ = proxy.send_event(UserEvent::EvalJs(format!(
                        "window.__rhmInit && window.__rhmInit({json});"
                    )));
                }
            }
            IpcCommand::WindowClose => {
                let _ = proxy.send_event(UserEvent::CloseWindow);
            }
            IpcCommand::WindowMinimize => {
                let _ = proxy.send_event(UserEvent::MinimizeWindow);
            }
            IpcCommand::WindowDrag => {
                let _ = proxy.send_event(UserEvent::DragWindow);
            }
            IpcCommand::BrowseDir { current, lang } => {
                let proxy = proxy.clone();
                let is_ru = lang
                    .as_deref()
                    .map(|l| l.eq_ignore_ascii_case("ru"))
                    .unwrap_or_else(|| super::detect_initial_lang() == "ru");
                let title = if is_ru {
                    "Выберите папку установки Remote Harness MCP"
                } else {
                    "Choose Remote Harness MCP Install Folder"
                };
                thread::spawn(move || {
                    let mut dialog = rfd::FileDialog::new().set_title(title);
                    let cur_path = PathBuf::from(&current);
                    if cur_path.is_dir() {
                        dialog = dialog.set_directory(&cur_path);
                    } else if let Some(parent) = cur_path.parent().filter(|p| p.is_dir()) {
                        dialog = dialog.set_directory(parent);
                    }
                    if let Some(picked) = dialog.pick_folder() {
                        if let Ok(json) = serde_json::to_string(&picked.display().to_string()) {
                            let _ = proxy.send_event(UserEvent::EvalJs(format!(
                                "window.__rhmSetInstallDir && window.__rhmSetInstallDir({json});"
                            )));
                        }
                    }
                });
            }
            IpcCommand::StartInstall {
                install_dir,
                add_to_path,
                create_shortcuts,
                autostart_tray,
                launch_after,
                install_hid_driver,
            } => {
                let proxy = proxy.clone();
                let options = InstallOptions {
                    install_dir: PathBuf::from(install_dir),
                    add_to_path,
                    create_shortcuts,
                    autostart_tray,
                    launch_after,
                    install_hid_driver,
                    source_dir: cli.source_dir.clone(),
                    allow_download: !cli.offline,
                };
                thread::spawn(move || {
                    let hooks = default_hooks();
                    let result = run_install(&options, hooks.as_ref(), |ev: ProgressEvent| {
                        if let Ok(json) = serde_json::to_string(&ev) {
                            let _ = proxy.send_event(UserEvent::EvalJs(format!(
                                "window.__rhmOnProgress && window.__rhmOnProgress({json});"
                            )));
                        }
                    });
                    let payload: CompletePayload<InstallResult> = match result {
                        Ok(data) => CompletePayload {
                            ok: true,
                            data: Some(data),
                            error: None,
                        },
                        Err(e) => CompletePayload {
                            ok: false,
                            data: None,
                            error: Some(format!("{e:#}")),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        let _ = proxy.send_event(UserEvent::EvalJs(format!(
                            "window.__rhmOnInstallComplete && window.__rhmOnInstallComplete({json});"
                        )));
                    }
                });
            }
            IpcCommand::StartUninstall { install_dir } => {
                let proxy = proxy.clone();
                let dir = PathBuf::from(install_dir);
                thread::spawn(move || {
                    let hooks = default_hooks();
                    let result = run_uninstall(&dir, hooks.as_ref(), |ev: ProgressEvent| {
                        if let Ok(json) = serde_json::to_string(&ev) {
                            let _ = proxy.send_event(UserEvent::EvalJs(format!(
                                "window.__rhmOnProgress && window.__rhmOnProgress({json});"
                            )));
                        }
                    });
                    let payload: CompletePayload<UninstallResult> = match result {
                        Ok(data) => CompletePayload {
                            ok: true,
                            data: Some(data),
                            error: None,
                        },
                        Err(e) => CompletePayload {
                            ok: false,
                            data: None,
                            error: Some(format!("{e:#}")),
                        },
                    };
                    if let Ok(json) = serde_json::to_string(&payload) {
                        let _ = proxy.send_event(UserEvent::EvalJs(format!(
                            "window.__rhmOnUninstallComplete && window.__rhmOnUninstallComplete({json});"
                        )));
                    }
                });
            }
            IpcCommand::LaunchApp { install_dir } => {
                let hooks = default_hooks();
                let _ = hooks.launch_installed_app(&PathBuf::from(install_dir));
                let _ = proxy.send_event(UserEvent::CloseWindow);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{installer_webview2_data_dir_from, is_allowed_installer_navigation, resolve_lang};

    #[test]
    fn resolve_lang_detects_russian_windows_lcid() {
        assert_eq!(resolve_lang(None, Some(0x0419)), "ru");
        assert_eq!(resolve_lang(None, Some(0x0819)), "ru");
        assert_eq!(resolve_lang(None, Some(0x0409)), "en");
        assert_eq!(resolve_lang(None, None), "en");
    }

    #[test]
    fn resolve_lang_respects_env_override() {
        assert_eq!(resolve_lang(Some("ru"), Some(0x0409)), "ru");
        assert_eq!(resolve_lang(Some("ru-RU"), Some(0x0409)), "ru");
        assert_eq!(resolve_lang(Some("en"), Some(0x0419)), "en");
        assert_eq!(resolve_lang(Some("EN_US"), Some(0x0419)), "en");
        // Unrecognized or empty override falls back to Windows LCID
        assert_eq!(resolve_lang(Some(""), Some(0x0419)), "ru");
        assert_eq!(resolve_lang(Some("fr"), Some(0x0419)), "ru");
    }

    #[test]
    fn installer_navigation_allows_only_blank_and_single_initial_html() {
        let allow = AtomicBool::new(true);
        assert!(is_allowed_installer_navigation("about:blank", &allow));
        assert!(is_allowed_installer_navigation("ABOUT:BLANK", &allow));
        assert!(allow.load(Ordering::Acquire));

        assert!(is_allowed_installer_navigation(
            "data:text/html;charset=utf-8;base64,PGh0bWw+PC9odG1sPg==",
            &allow
        ));
        assert!(!allow.load(Ordering::Acquire));
        assert!(!is_allowed_installer_navigation(
            "data:text/html,<script>alert(1)</script>",
            &allow
        ));

        assert!(!is_allowed_installer_navigation(
            "https://example.com",
            &AtomicBool::new(true)
        ));
        assert!(!is_allowed_installer_navigation(
            "http://127.0.0.1:8080/",
            &AtomicBool::new(true)
        ));
        assert!(!is_allowed_installer_navigation(
            "file:///C:/Windows/win.ini",
            &AtomicBool::new(true)
        ));
        assert!(!is_allowed_installer_navigation(
            "javascript:alert(1)",
            &AtomicBool::new(true)
        ));
    }

    #[test]
    fn installer_webview2_data_dir_prefers_local_app_data() {
        let dir = installer_webview2_data_dir_from(
            Some(OsStr::new(r"C:\Users\Test\AppData\Local")),
            Some(OsStr::new(r"C:\Users\Test\AppData\Roaming")),
        )
        .expect("resolved data dir");
        assert_eq!(
            dir,
            PathBuf::from(r"C:\Users\Test\AppData\Local")
                .join("RemoteHarnessMCP")
                .join("InstallerWebView2")
        );
        assert!(installer_webview2_data_dir_from(Some(OsStr::new("")), None).is_none());
    }
}
