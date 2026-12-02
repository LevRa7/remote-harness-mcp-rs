use anyhow::Result;

use crate::cli::Cli;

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
    use std::thread;

    use anyhow::Result;
    use serde::{Deserialize, Serialize};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::windows::WindowExtWindows;
    use tao::window::WindowBuilder;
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
        },
        StartInstall {
            install_dir: String,
            add_to_path: bool,
            create_shortcuts: bool,
            autostart_tray: bool,
            launch_after: bool,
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

        let window = WindowBuilder::new()
            .with_title(format!("{APP_NAME} Setup"))
            .with_inner_size(LogicalSize::new(720.0, 520.0))
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(false)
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

        let webview = WebViewBuilder::new()
            .with_background_color((14, 20, 20, 255))
            .with_html(INDEX_HTML)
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
            IpcCommand::BrowseDir { current } => {
                let proxy = proxy.clone();
                thread::spawn(move || {
                    let mut dialog = rfd::FileDialog::new()
                        .set_title("Choose Remote Harness MCP Install Folder");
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
            } => {
                let proxy = proxy.clone();
                let options = InstallOptions {
                    install_dir: PathBuf::from(install_dir),
                    add_to_path,
                    create_shortcuts,
                    autostart_tray,
                    launch_after,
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
