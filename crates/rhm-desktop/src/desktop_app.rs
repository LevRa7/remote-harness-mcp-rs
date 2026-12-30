//! Native Windows, Linux & macOS GUI & System Tray event loop (`tao` + `wry` WebView + `tray-icon`).

use std::borrow::Cow;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{
    Icon as TrayIconImage, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};
use wry::WebViewBuilder;

use crate::config::DesktopConfig;
use crate::controller::{CommandOutcome, NodeController};
use crate::icon::{generate_rgba_icon, ICON_SIZE};
use crate::ipc::{parse_command, UiCommand};
use crate::state::NodeStatus;

const INDEX_HTML: &str = include_str!("ui/index.html");
const DEV_UI_ENV: &str = "RHM_DEV_UI";
const UI_OVERRIDE_FILENAME: &str = "ui-override.html";
const CUSTOM_CSS_FILENAME: &str = "custom.css";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
enum UserEvent {
    StateUpdated,
    ReloadUi,
    IpcMessage(String),
    TrayMenu(MenuId),
    TrayLeftClick,
    Toast(String),
    FillMcpModal(String),
    RestartToUpdate(PathBuf),
}

pub fn run() -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        enrich_unix_path();
        #[cfg(target_os = "linux")]
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
            && (std::env::var_os("WSL_DISTRO_NAME").is_some()
                || std::env::var_os("RHM_SOFTWARE_RENDER").is_some())
        {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }

    let config = DesktopConfig::load();
    let auto_start = config.auto_start && config.onboarding_completed;
    let initial_lang = config.language.clone();
    let init_ru = initial_lang == "ru";
    let app_data_dir = DesktopConfig::app_data_dir();
    let mut instance_guard = match acquire_single_instance(&app_data_dir) {
        Some(guard) => Some(guard),
        None => {
            tracing::info!("rhm-desktop is already running; exiting duplicate instance");
            return Ok(());
        }
    };
    let config_path = DesktopConfig::default_config_path();
    let controller = NodeController::new(config, config_path)?;

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Forward controller state changes to the UI event loop.
    {
        let proxy = proxy.clone();
        controller.set_on_change(Arc::new(move || {
            let _ = proxy.send_event(UserEvent::StateUpdated);
        }));
    }

    // Forward updater state changes and restart requests to the UI event loop.
    {
        let proxy_upd = proxy.clone();
        rhm_core::updater::register_update_listener(Arc::new(move || {
            let _ = proxy_upd.send_event(UserEvent::StateUpdated);
        }));
        let proxy_rst = proxy.clone();
        rhm_core::updater::register_restart_handler(Arc::new(move |exe| {
            let _ = proxy_rst.send_event(UserEvent::RestartToUpdate(exe));
        }));
        rhm_core::updater::start_background_update_checker();
    }

    // Background 1-second sync thread for live tool-call counts & remote node_control updates.
    {
        let ctrl = Arc::clone(&controller);
        let proxy = proxy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            if ctrl.sync_from_node() {
                let _ = proxy.send_event(UserEvent::StateUpdated);
            }
        });
    }

    // Lightweight background watcher for live UI hot-reload (RHM_DEV_UI, ui-override.html, custom.css).
    spawn_ui_watcher(app_data_dir.clone(), proxy.clone());

    // Native Window (adapt initial & min size to the primary monitor's logical work area)
    let monitor_logical = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())
        .map(|monitor| monitor.size().to_logical::<f64>(monitor.scale_factor()));
    let (initial_size, min_size) = compute_window_sizes(monitor_logical);

    let win_rgba = generate_rgba_icon(NodeStatus::Stopped);
    let win_icon = WindowIcon::from_rgba(win_rgba, ICON_SIZE, ICON_SIZE).ok();
    // Note: `tao 0.30`'s `WindowBuilderExtUnix` has no `.with_app_id`, and
    // `EventLoopBuilderExtUnix::with_app_id` passes straight to `gtk::Application::new`
    // which rejects non-dotted IDs like `"rhm-desktop"`. On Linux, GTK3 derives
    // `prgname` / `WM_CLASS` / Wayland `app_id` from the binary name (`rhm-desktop`),
    // matching `/usr/share/applications/rhm-desktop.desktop` (`StartupWMClass=rhm-desktop`).
    let window = WindowBuilder::new()
        .with_title("Remote Harness MCP")
        .with_inner_size(initial_size)
        .with_min_inner_size(min_size)
        .with_window_icon(win_icon)
        .build(&event_loop)?;

    // WebView (WebView2 on Windows, WKWebView on macOS, WebKitGTK on Linux)
    let (initial_html, initial_overridden) = load_ui_html(&app_data_dir);
    if initial_overridden {
        tracing::info!(
            dir = %app_data_dir.display(),
            "Loaded custom/overridden desktop UI"
        );
    }
    let ipc_proxy = proxy.clone();
    #[cfg(windows)]
    let mut web_context = {
        let data_dir = webview2_data_dir();
        if let Some(ref dir) = data_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        wry::WebContext::new(data_dir)
    };
    #[cfg(windows)]
    let webview_builder = WebViewBuilder::with_web_context(&mut web_context);
    #[cfg(not(windows))]
    let webview_builder = WebViewBuilder::new();
    let allow_internal_html_load = Arc::new(AtomicBool::new(true));
    let nav_allow_html = Arc::clone(&allow_internal_html_load);
    let webview_builder = webview_builder
        .with_background_color((0x0E, 0x14, 0x14, 0xFF))
        .with_devtools(cfg!(debug_assertions))
        .with_html(initial_html)
        .with_navigation_handler(move |url| {
            let allowed = is_allowed_webview_navigation_with_internal_html(&url, &nav_allow_html);
            if !allowed {
                tracing::warn!(%url, "Blocked unexpected WebView navigation");
            }
            allowed
        })
        .with_new_window_req_handler(|url| {
            tracing::warn!(%url, "Blocked WebView popup window request");
            false
        })
        .with_drag_drop_handler(|_| true)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::IpcMessage(req.into_body()));
        });
    #[cfg(any(windows, target_os = "macos"))]
    let webview = webview_builder.build(&window)?;
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| anyhow::anyhow!("missing GTK default vbox"))?;
        webview_builder.build_gtk(vbox)?
    };

    // System Tray Menu
    let tray_menu = Menu::new();
    let item_show_hide = MenuItem::new(
        if init_ru {
            "Показать / скрыть Remote Harness"
        } else {
            "Show / Hide Remote Harness"
        },
        true,
        None,
    );
    let item_status = MenuItem::new(
        if init_ru {
            "Статус: ОСТАНОВЛЕН"
        } else {
            "Status: STOPPED"
        },
        false,
        None,
    );
    let item_pause = MenuItem::new(if init_ru { "Пауза" } else { "Pause" }, false, None);
    let item_mode = MenuItem::new(
        if init_ru {
            "Режим: Полный доступ"
        } else {
            "Mode: Full access"
        },
        true,
        None,
    );
    let item_copy_mcp = MenuItem::new(
        if init_ru {
            "Копировать MCP-эндпоинт"
        } else {
            "Copy MCP Endpoint"
        },
        true,
        None,
    );
    let item_restart = MenuItem::new(
        if init_ru {
            "Перезапустить узел"
        } else {
            "Restart Node"
        },
        true,
        None,
    );
    let item_reset_ui = MenuItem::new(
        if init_ru {
            "Сбросить UI по умолчанию"
        } else {
            "Reset UI to Built-in"
        },
        true,
        None,
    );
    let item_quit = MenuItem::new(if init_ru { "Выход" } else { "Quit" }, true, None);

    tray_menu.append(&item_show_hide)?;
    tray_menu.append(&PredefinedMenuItem::separator())?;
    tray_menu.append(&item_status)?;
    tray_menu.append(&item_pause)?;
    tray_menu.append(&item_mode)?;
    tray_menu.append(&item_copy_mcp)?;
    tray_menu.append(&item_restart)?;
    tray_menu.append(&item_reset_ui)?;
    tray_menu.append(&PredefinedMenuItem::separator())?;
    tray_menu.append(&item_quit)?;

    let tray_rgba = generate_rgba_icon(NodeStatus::Stopped);
    let tray_icon_img = TrayIconImage::from_rgba(tray_rgba, ICON_SIZE, ICON_SIZE)?;
    let tray_icon: Option<TrayIcon> = match TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("Remote Harness MCP")
        .with_icon(tray_icon_img)
        .build()
    {
        Ok(tray) => Some(tray),
        Err(err) => {
            tracing::warn!("System tray unavailable; continuing without tray icon: {err}");
            None
        }
    };

    // Forward tray menu & icon click events into the tao event loop.
    if tray_icon.is_some() {
        let proxy_menu = proxy.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = proxy_menu.send_event(UserEvent::TrayMenu(event.id));
        }));
        let proxy_tray = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = proxy_tray.send_event(UserEvent::TrayLeftClick);
            }
        }));
    }

    if auto_start {
        controller.start_node();
    }

    let mut last_tray_status = NodeStatus::Stopped;
    let mut last_tray_lang = initial_lang;
    let mut opened_auth_urls: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut clipboard: Option<arboard::Clipboard> = None;
    let id_show_hide = item_show_hide.id().clone();
    let id_pause = item_pause.id().clone();
    let id_mode = item_mode.id().clone();
    let id_copy_mcp = item_copy_mcp.id().clone();
    let id_restart = item_restart.id().clone();
    let id_reset_ui = item_reset_ui.id().clone();
    let id_quit = item_quit.id().clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if tray_icon.is_some() {
                    // Closing the window minimizes to system tray instead of exiting.
                    window.set_visible(false);
                } else {
                    controller.shutdown_blocking();
                    *control_flow = ControlFlow::Exit;
                }
            }

            Event::UserEvent(UserEvent::TrayLeftClick) => {
                let visible = window.is_visible();
                window.set_visible(!visible);
                if !visible {
                    window.set_focus();
                }
            }

            Event::UserEvent(UserEvent::StateUpdated) => {
                let snap = controller.snapshot();
                let is_ru = snap.language == "ru";
                let status_text = localized_status(snap.status, is_ru);

                // Update localized tray menu items
                item_show_hide.set_text(if is_ru {
                    "Показать / скрыть Remote Harness"
                } else {
                    "Show / Hide Remote Harness"
                });
                item_status.set_text(if is_ru {
                    format!("Статус: {status_text}")
                } else {
                    format!("Status: {status_text}")
                });
                let can_pause = matches!(snap.status, NodeStatus::Online | NodeStatus::Paused);
                item_pause.set_enabled(can_pause);
                item_pause.set_text(match (snap.paused, is_ru) {
                    (true, true) => "Продолжить",
                    (false, true) => "Пауза",
                    (true, false) => "Resume",
                    (false, false) => "Pause",
                });
                item_mode.set_text(match (snap.read_only, is_ru) {
                    (true, true) => "Режим: Только чтение (нажмите для полного)",
                    (false, true) => "Режим: Полный доступ (нажмите для чтения)",
                    (true, false) => "Mode: Read-only (click for Full)",
                    (false, false) => "Mode: Full access (click for Read-only)",
                });
                item_copy_mcp.set_enabled(snap.credentials_ready);
                item_copy_mcp.set_text(if is_ru {
                    "Копировать MCP-эндпоинт"
                } else {
                    "Copy MCP Endpoint"
                });
                item_restart.set_text(if is_ru {
                    "Перезапустить узел"
                } else {
                    "Restart Node"
                });
                item_reset_ui.set_text(if is_ru {
                    "Сбросить UI по умолчанию"
                } else {
                    "Reset UI to Built-in"
                });
                item_quit.set_text(if is_ru { "Выход" } else { "Quit" });

                if snap.status != last_tray_status {
                    last_tray_status = snap.status;
                    let rgba = generate_rgba_icon(snap.status);
                    if let Some(ref tray) = tray_icon {
                        if let Ok(icon) =
                            TrayIconImage::from_rgba(rgba.clone(), ICON_SIZE, ICON_SIZE)
                        {
                            let _ = tray.set_icon(Some(icon));
                        }
                        let _ =
                            tray.set_tooltip(Some(format!("Remote Harness MCP — {status_text}")));
                    }
                    if let Ok(win_ic) = WindowIcon::from_rgba(rgba, ICON_SIZE, ICON_SIZE) {
                        window.set_window_icon(Some(win_ic));
                    }
                } else if snap.language != last_tray_lang {
                    if let Some(ref tray) = tray_icon {
                        let _ =
                            tray.set_tooltip(Some(format!("Remote Harness MCP — {status_text}")));
                    }
                }
                last_tray_lang = snap.language.clone();

                // Auto-open Tailscale login, NeedsHTTPS, and NeedsFunnel URLs in the browser
                // once per unique URL so setup guides the user through every required step.
                if snap.status == NodeStatus::Stopped || snap.tunnel_verified {
                    opened_auth_urls.clear();
                } else if let Some(ref auth_url) = snap.tailscale_auth_url {
                    if opened_auth_urls.insert(auth_url.clone()) {
                        open_url_in_browser(auth_url);
                    }
                }

                // Push state JSON to WebView2
                if let Ok(json) = serde_json::to_string(&snap) {
                    let script =
                        format!("window.__rhmUpdateState && window.__rhmUpdateState({json});");
                    let _ = webview.evaluate_script(&script);
                }
            }

            Event::UserEvent(UserEvent::ReloadUi) => {
                let (html, is_overridden) = load_ui_html(&app_data_dir);
                tracing::info!(overridden = is_overridden, "Hot-reloading desktop UI");
                allow_internal_html_load.store(true, Ordering::Release);
                let _ = webview.load_html(&html);
                let proxy = proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    let _ = proxy.send_event(UserEvent::StateUpdated);
                });
            }

            Event::UserEvent(UserEvent::FillMcpModal(json_str)) => {
                let script =
                    format!("window.__rhmFillMcpModal && window.__rhmFillMcpModal({json_str});");
                let _ = webview.evaluate_script(&script);
            }
            Event::UserEvent(UserEvent::Toast(msg)) => {
                if let Ok(encoded) = serde_json::to_string(&msg) {
                    let script = format!("window.__rhmToast && window.__rhmToast({encoded});");
                    let _ = webview.evaluate_script(&script);
                }
            }

            Event::UserEvent(UserEvent::RestartToUpdate(exe)) => {
                controller.shutdown_blocking();
                // Release the lock before spawning the updated process so it can acquire it.
                instance_guard.take();
                spawn_restarted_executable(&exe);
                *control_flow = ControlFlow::Exit;
            }

            Event::UserEvent(UserEvent::IpcMessage(raw)) => match parse_command(&raw) {
                Ok(cmd) => match controller.handle_command(cmd) {
                    CommandOutcome::Handled => {}
                    CommandOutcome::PickWorkspace => {
                        let ctrl = Arc::clone(&controller);
                        let proxy = proxy.clone();
                        let snap = ctrl.snapshot();
                        let current = snap.workspace;
                        let is_ru = snap.language == "ru";
                        std::thread::spawn(move || {
                            let title = if is_ru {
                                "Выберите рабочую папку"
                            } else {
                                "Select Workspace Folder"
                            };
                            let cur_path = PathBuf::from(&current);
                            let initial_dir = cur_path.is_dir().then_some(cur_path);
                            if let Some(folder) = pick_folder_native(title, initial_dir.as_deref())
                            {
                                let chosen = folder.to_string_lossy().into_owned();
                                let _ =
                                    ctrl.handle_command(UiCommand::SetWorkspace { path: chosen });
                                let msg = if is_ru {
                                    "Рабочая папка обновлена"
                                } else {
                                    "Workspace updated"
                                };
                                let _ = proxy.send_event(UserEvent::Toast(msg.to_string()));
                            }
                        });
                    }
                    CommandOutcome::CopyText { label, text } => {
                        if let Err(err) = copy_to_clipboard(&mut clipboard, &text) {
                            controller.push_log("WARN", format!("Clipboard error: {err}"));
                            let is_ru = controller.snapshot().language == "ru";
                            let msg = if is_ru {
                                format!("Не удалось скопировать: {label}")
                            } else {
                                format!("Failed to copy {label}")
                            };
                            let _ = proxy.send_event(UserEvent::Toast(msg));
                        }
                    }
                    CommandOutcome::PickMcpFolder => {
                        let ctrl = Arc::clone(&controller);
                        let proxy = proxy.clone();
                        let snap = ctrl.snapshot();
                        let is_ru = snap.language == "ru";
                        std::thread::spawn(move || {
                            let title = if is_ru {
                                "Выберите папку с MCP-сервером"
                            } else {
                                "Select Local MCP Server Folder"
                            };
                            if let Some(folder) = pick_folder_native(title, None) {
                                match rhm_core::tools_hub::detect_mcp_from_folder(&folder) {
                                    Ok(detected) => {
                                        if let Ok(json_str) = serde_json::to_string(&detected) {
                                            let _ =
                                                proxy.send_event(UserEvent::FillMcpModal(json_str));
                                        }
                                        let msg = if is_ru {
                                            format!("Определён MCP: {}", detected.name)
                                        } else {
                                            format!("Detected MCP: {}", detected.name)
                                        };
                                        let _ = proxy.send_event(UserEvent::Toast(msg));
                                    }
                                    Err(err) => {
                                        let _ = proxy.send_event(UserEvent::Toast(err));
                                    }
                                }
                            }
                        });
                    }
                    CommandOutcome::PickSkillsDir => {
                        let ctrl = Arc::clone(&controller);
                        let proxy = proxy.clone();
                        let snap = ctrl.snapshot();
                        let current = snap.tools_hub.skills_dir;
                        let is_ru = snap.language == "ru";
                        std::thread::spawn(move || {
                            let title = if is_ru {
                                "Выберите папку Skills"
                            } else {
                                "Select Skills Folder"
                            };
                            let cur_path = PathBuf::from(&current);
                            let initial_dir = cur_path.is_dir().then_some(cur_path);
                            if let Some(folder) = pick_folder_native(title, initial_dir.as_deref())
                            {
                                let chosen = folder.to_string_lossy().into_owned();
                                let _ = ctrl.handle_command(UiCommand::ToolsSetSkillsDir {
                                    path: Some(chosen),
                                });
                                let msg = if is_ru {
                                    "Папка Skills обновлена"
                                } else {
                                    "Skills folder updated"
                                };
                                let _ = proxy.send_event(UserEvent::Toast(msg.to_string()));
                            }
                        });
                    }
                    CommandOutcome::PickGuiStorageDir => {
                        let ctrl = Arc::clone(&controller);
                        let proxy = proxy.clone();
                        let snap = ctrl.snapshot();
                        let current = snap.gui_agent.snapshot.hardware.storage_root;
                        std::thread::spawn(move || {
                            let cur_path = PathBuf::from(&current);
                            let initial_dir = cur_path.is_dir().then_some(cur_path);
                            if let Some(folder) = pick_folder_native(
                                "Select GUI Agent Models Folder",
                                initial_dir.as_deref(),
                            ) {
                                let chosen = folder.to_string_lossy().into_owned();
                                let _ = ctrl.handle_command(UiCommand::GuiAgentAction {
                                    payload: serde_json::json!({
                                        "op": "update_settings",
                                        "storage_dir": chosen,
                                    }),
                                });
                                let _ = proxy.send_event(UserEvent::Toast(
                                    "GUI Agent storage folder updated".to_string(),
                                ));
                            }
                        });
                    }
                    CommandOutcome::OpenFolder { path } => {
                        #[cfg(windows)]
                        {
                            let _ = std::process::Command::new("explorer.exe")
                                .arg(&path)
                                .spawn();
                        }
                        #[cfg(target_os = "macos")]
                        {
                            let _ = std::process::Command::new("open").arg(&path).spawn();
                        }
                        #[cfg(all(unix, not(target_os = "macos")))]
                        {
                            let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
                        }
                    }
                    CommandOutcome::OpenUrl { url } => {
                        open_url_in_browser(&url);
                    }
                    CommandOutcome::ShowMcpQr { payload_json } => {
                        let script = format!(
                            "window.openQrModalFor && window.openQrModalFor({payload_json});"
                        );
                        let _ = webview.evaluate_script(&script);
                    }
                    CommandOutcome::QuitApp => {
                        controller.shutdown_blocking();
                        *control_flow = ControlFlow::Exit;
                    }
                },
                Err(err) => {
                    controller.push_log("WARN", format!("Invalid IPC command: {err}"));
                }
            },

            Event::UserEvent(UserEvent::TrayMenu(id)) => {
                if id == id_show_hide {
                    let visible = window.is_visible();
                    window.set_visible(!visible);
                    if !visible {
                        window.set_focus();
                    }
                } else if id == id_pause {
                    let paused = controller.snapshot().paused;
                    let _ = controller.handle_command(UiCommand::SetPaused { paused: !paused });
                } else if id == id_mode {
                    let ro = controller.snapshot().read_only;
                    let _ = controller.handle_command(UiCommand::SetReadOnly { read_only: !ro });
                } else if id == id_copy_mcp {
                    let snap = controller.snapshot();
                    if copy_to_clipboard(&mut clipboard, &snap.mcp_endpoint).is_ok() {
                        let msg = if snap.language == "ru" {
                            "MCP-эндпоинт скопирован"
                        } else {
                            "MCP Endpoint copied"
                        };
                        let _ = proxy.send_event(UserEvent::Toast(msg.to_string()));
                    }
                } else if id == id_restart {
                    let _ = controller.handle_command(UiCommand::RestartNode);
                } else if id == id_reset_ui {
                    let _ = std::fs::remove_file(app_data_dir.join(UI_OVERRIDE_FILENAME));
                    let _ = std::fs::remove_file(app_data_dir.join(CUSTOM_CSS_FILENAME));
                    allow_internal_html_load.store(true, Ordering::Release);
                    let _ = webview.load_html(&assemble_desktop_html(INDEX_HTML));
                    let is_ru = controller.snapshot().language == "ru";
                    let msg = if is_ru {
                        "Интерфейс сброшен по умолчанию"
                    } else {
                        "UI reset to built-in"
                    };
                    let proxy = proxy.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(150));
                        let _ = proxy.send_event(UserEvent::StateUpdated);
                        let _ = proxy.send_event(UserEvent::Toast(msg.to_string()));
                    });
                } else if id == id_quit {
                    controller.shutdown_blocking();
                    *control_flow = ControlFlow::Exit;
                }
            }

            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                window.set_visible(true);
                window.set_focus();
            }

            _ => {}
        }
    });
}

/// Compute initial and minimum logical window sizes adapted to the monitor's logical area.
/// Targets 1020x745 (min 380x520) while never exceeding ~92% of monitor width or ~88% of
/// monitor height so the full Node dashboard fits snugly with zero scrolling and no dead space.
fn compute_window_sizes(
    monitor_logical: Option<LogicalSize<f64>>,
) -> (LogicalSize<f64>, LogicalSize<f64>) {
    const TARGET_W: f64 = 1020.0;
    const TARGET_H: f64 = 745.0;
    const BASE_MIN_W: f64 = 380.0;
    const BASE_MIN_H: f64 = 520.0;

    let (init_w, init_h) = match monitor_logical {
        Some(mon) if mon.width > 0.0 && mon.height > 0.0 => {
            let max_w = (mon.width * 0.92).floor();
            let max_h = (mon.height * 0.88).floor();
            (
                TARGET_W.min(max_w).max(480.0),
                TARGET_H.min(max_h).max(420.0),
            )
        }
        _ => (TARGET_W, TARGET_H),
    };

    let min_w = BASE_MIN_W.min(init_w);
    let min_h = BASE_MIN_H.min(init_h);

    (
        LogicalSize::new(init_w, init_h),
        LogicalSize::new(min_w, min_h),
    )
}

fn localized_status(status: NodeStatus, is_ru: bool) -> &'static str {
    if is_ru {
        match status {
            NodeStatus::Stopped => "ОСТАНОВЛЕН",
            NodeStatus::Starting => "ЗАПУСК",
            NodeStatus::Online => "ОНЛАЙН",
            NodeStatus::Paused => "ПАУЗА",
            NodeStatus::Error => "ОШИБКА",
        }
    } else {
        status.label()
    }
}

#[cfg(target_os = "linux")]
fn copy_via_linux_cli(text: &str) -> bool {
    use std::io::Write;
    use std::process::Stdio;

    let candidates: &[(&str, &[&str])] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
            ("wl-copy", &[]),
        ]
    };

    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let wrote = stdin.write_all(text.as_bytes()).is_ok();
                drop(stdin);
                if wrote && child.wait().is_ok_and(|s| s.success()) {
                    return true;
                }
            }
        }
    }
    false
}

fn copy_to_clipboard(clipboard: &mut Option<arboard::Clipboard>, text: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if copy_via_linux_cli(text) {
        return Ok(());
    }
    if clipboard.is_none() {
        *clipboard = Some(arboard::Clipboard::new()?);
    }
    if let Some(cb) = clipboard.as_mut() {
        if let Err(err) = cb.set_text(text.to_string()) {
            let mut fresh = arboard::Clipboard::new()?;
            fresh.set_text(text.to_string()).map_err(|_| err)?;
            *clipboard = Some(fresh);
        }
    }
    Ok(())
}

const MAX_BROWSER_URL_LEN: usize = 2048;

#[cfg(windows)]
fn webview2_data_dir() -> Option<PathBuf> {
    webview2_data_dir_from(
        std::env::var_os("LOCALAPPDATA").as_deref(),
        std::env::var_os("APPDATA").as_deref(),
    )
}

#[cfg(any(windows, test))]
fn webview2_data_dir_from(
    local_app_data: Option<&std::ffi::OsStr>,
    app_data: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    local_app_data
        .filter(|v| !v.is_empty())
        .or_else(|| app_data.filter(|v| !v.is_empty()))
        .map(|base| {
            PathBuf::from(base)
                .join("RemoteHarnessMCP")
                .join("WebView2")
        })
}

/// Allow `is_allowed_webview_navigation` plus a single app-initiated
/// `data:text/html` navigation used by Windows WebView2's `NavigateToString`
/// (`with_html` / `load_html`). Subsequent `data:` navigations remain blocked.
fn is_allowed_webview_navigation_with_internal_html(
    url: &str,
    allow_internal_html_load: &AtomicBool,
) -> bool {
    if is_allowed_webview_navigation(url) {
        return true;
    }
    let trimmed = url.trim();
    trimmed
        .get(..14)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:text/html"))
        && allow_internal_html_load.swap(false, Ordering::AcqRel)
}

/// Allow only the WebView's initial document (`about:blank`) and loopback/app
/// origins; block arbitrary external URLs, `file://`, `javascript:`, and `data:`.
fn is_allowed_webview_navigation(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return true;
    }
    let rest = if trimmed
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else if trimmed
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return false;
        };
        let after = &authority[end + 1..];
        if let Some(port) = after.strip_prefix(':') {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
        } else if !after.is_empty() {
            return false;
        }
        &authority[..=end]
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                    return false;
                }
                h
            }
            None => authority,
        }
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]" | "wry.localhost"
    )
}

/// Validate a URL before it is handed to an OS browser launcher (SEC-09).
///
/// Enforces an `http(s)://` scheme, a dot-qualified host authority without
/// userinfo, and a byte-level allowlist of RFC 3986 URL characters with
/// well-formed `%HH` percent-encodings.
fn is_safe_browser_url(url: &str) -> bool {
    if url.len() > MAX_BROWSER_URL_LEN {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => authority,
    };
    if host.is_empty() || !host.contains('.') || host.split('.').any(|seg| seg.is_empty()) {
        return false;
    }
    url.as_bytes().iter().all(|&b| {
        matches!(
            b,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'-'
                | b'.'
                | b'_'
                | b'~'
                | b'%'
                | b':'
                | b'/'
                | b'?'
                | b'#'
                | b'['
                | b']'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
        )
    }) && percent_encoding_is_well_formed(url)
}

/// Every `%` in a browser-opened URL must introduce a strict `%HH` encoding.
fn percent_encoding_is_well_formed(url: &str) -> bool {
    let bytes = url.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

#[cfg(any(windows, test))]
fn windows_rundll32_path(system_root: Option<&std::ffi::OsStr>) -> PathBuf {
    match system_root.filter(|s| !s.is_empty()) {
        Some(root) => {
            let mut path = PathBuf::from(root);
            path.push("System32");
            path.push("rundll32.exe");
            path
        }
        None => PathBuf::from("rundll32.exe"),
    }
}

fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    if !is_safe_browser_url(trimmed) {
        tracing::warn!("Blocked unsafe browser URL");
        return;
    }
    #[cfg(windows)]
    {
        let rundll32 = windows_rundll32_path(std::env::var_os("SystemRoot").as_deref());
        let _ = Command::new(&rundll32)
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Ensure standard user bin directories are present in `PATH` when launched from a
/// Linux desktop menu (`.desktop` entry) or macOS `.app`/menu where shell login profiles aren't sourced.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn enrich_unix_path() {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates.push(home.join(".local/bin"));
        candidates.push(home.join(".opencode/bin"));
        candidates.push(home.join(".omp/bin"));
        candidates.push(home.join(".bun/bin"));
        candidates.push(home.join(".cargo/bin"));
    }
    #[cfg(target_os = "macos")]
    candidates.push(PathBuf::from("/opt/homebrew/bin"));
    candidates.push(PathBuf::from("/usr/local/bin"));

    let existing: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|val| std::env::split_paths(&val).collect())
        .unwrap_or_default();

    let mut missing: Vec<PathBuf> = Vec::new();
    for dir in candidates {
        if dir.is_dir() && !existing.iter().any(|p| p == &dir) && !missing.iter().any(|p| p == &dir)
        {
            missing.push(dir);
        }
    }
    if missing.is_empty() {
        return;
    }

    missing.extend(existing);
    if let Ok(joined) = std::env::join_paths(missing) {
        std::env::set_var("PATH", joined);
    }
}

/// Open a native folder picker via `rfd` on Windows and macOS.
#[cfg(any(windows, target_os = "macos"))]
fn pick_folder_native(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(dir) = initial_dir {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder()
}

/// Open a native folder picker via `rfd::AsyncFileDialog` on a lightweight Tokio runtime,
/// falling back on Linux to `zenity` or `kdialog` only when `xdg-desktop-portal` is unavailable.
#[cfg(target_os = "linux")]
fn pick_folder_native(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    if !is_xdg_desktop_portal_available() {
        tracing::warn!(
            "xdg-desktop-portal is unavailable; falling back to zenity/kdialog folder picker"
        );
        return pick_folder_linux_fallback(title, initial_dir);
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Failed to build Tokio runtime for xdg-desktop-portal folder picker; falling back to zenity/kdialog"
            );
            return pick_folder_linux_fallback(title, initial_dir);
        }
    };

    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(dir) = initial_dir {
        dialog = dialog.set_directory(dir);
    }
    rt.block_on(dialog.pick_folder())
        .map(|handle| handle.path().to_path_buf())
}

#[cfg(target_os = "linux")]
fn is_xdg_desktop_portal_available() -> bool {
    if let Ok(out) = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.NameHasOwner",
            "string:org.freedesktop.portal.Desktop",
        ])
        .output()
    {
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).contains("boolean true");
        }
    }

    if let Ok(out) = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.DBus",
            "--object-path",
            "/org/freedesktop/DBus",
            "--method",
            "org.freedesktop.DBus.NameHasOwner",
            "org.freedesktop.portal.Desktop",
        ])
        .output()
    {
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).contains("true");
        }
    }

    if let Ok(status) = Command::new("pgrep")
        .args(["-x", "xdg-desktop-portal"])
        .status()
    {
        return status.success();
    }

    false
}

#[cfg(target_os = "linux")]
fn pick_folder_linux_fallback(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut zenity = Command::new("zenity");
    zenity.args(["--file-selection", "--directory", "--title", title]);
    if let Some(dir) = initial_dir {
        let mut arg = dir.as_os_str().to_os_string();
        arg.push("/");
        zenity.arg("--filename").arg(arg);
    }
    if let Ok(out) = zenity.output() {
        if out.status.success() {
            let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return (!chosen.is_empty()).then(|| PathBuf::from(chosen));
        }
        // zenity ran and user cancelled; don't open a second dialog.
        return None;
    }

    let mut kdialog = Command::new("kdialog");
    kdialog.arg("--getexistingdirectory");
    if let Some(dir) = initial_dir {
        kdialog.arg(dir);
    } else {
        kdialog.arg(".");
    }
    kdialog.args(["--title", title]);
    if let Ok(out) = kdialog.output() {
        if out.status.success() {
            let chosen = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return (!chosen.is_empty()).then(|| PathBuf::from(chosen));
        }
    }

    None
}

/// Resolve the optional `RHM_DEV_UI` path from the process environment.
/// Only active in debug builds so release binaries cannot be redirected via env.
fn dev_ui_path() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var_os(DEV_UI_ENV)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// Neutralize case-insensitive `</style` sequences inside custom CSS so the
/// injected `<style id="rhm-custom-css">` element cannot be closed early.
fn escape_style_close(css: &str) -> Cow<'_, str> {
    const NEEDLE: &[u8] = b"</style";
    let bytes = css.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0;
    let mut i = 0;
    while i + NEEDLE.len() <= bytes.len() {
        if bytes[i..i + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE) {
            let buf = out.get_or_insert_with(|| String::with_capacity(css.len() + 16));
            buf.push_str(&css[last..i]);
            buf.push_str(r"\3c /style");
            i += NEEDLE.len();
            last = i;
        } else {
            i += 1;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&css[last..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(css),
    }
}

/// Inject an optional custom CSS overlay into `base_html` right before `</head>`
/// (or prepend it if `</head>` is absent). Preserves `base_html` intact when
/// `custom_css` is `None` or empty/whitespace-only.
fn compose_ui_html(base_html: &str, custom_css: Option<&str>) -> String {
    let Some(css) = custom_css.filter(|s| !s.trim().is_empty()) else {
        return base_html.to_string();
    };
    let safe_css = escape_style_close(css);
    let style_tag = format!("<style id=\"rhm-custom-css\">\n{safe_css}\n</style>");
    if let Some(pos) = base_html
        .find("</head>")
        .or_else(|| base_html.find("</HEAD>"))
    {
        let mut out = String::with_capacity(base_html.len() + style_tag.len() + 1);
        out.push_str(&base_html[..pos]);
        out.push_str(&style_tag);
        out.push('\n');
        out.push_str(&base_html[pos..]);
        out
    } else {
        format!("{style_tag}\n{base_html}")
    }
}

fn spawn_restarted_executable(exe: &Path) {
    #[cfg(target_os = "macos")]
    {
        if let Some(app_bundle) = macos_app_bundle_root(exe) {
            match Command::new("open").arg("-n").arg(app_bundle).spawn() {
                Ok(_) => return,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        bundle = %app_bundle.display(),
                        "Failed to relaunch via `open -n`, falling back to direct executable spawn"
                    );
                }
            }
        }
    }
    if let Err(err) = Command::new(exe).spawn() {
        tracing::error!(
            error = %err,
            path = %exe.display(),
            "Failed to launch updated executable"
        );
    }
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &Path) -> Option<&Path> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    (app_bundle.extension().and_then(|s| s.to_str()) == Some("app")).then_some(app_bundle)
}

fn assemble_desktop_html(base_html: &str) -> String {
    rhm_core::ui::inject_shared_ui(base_html)
        .replace("__CONNECT_2FA_HIDDEN__", " hidden")
        .replace("__CONNECT_HTTP_URL__", "")
        .replace("__CONNECT_SSE_URL__", "")
}

/// Load the desktop UI HTML with live override & custom CSS overlay support
/// (enabled only in debug builds).
///
/// Base HTML source priority (debug builds only):
/// 1. `RHM_DEV_UI` environment variable (if set and readable UTF-8 file)
/// 2. `<app_data_dir>/ui-override.html` (if present and readable UTF-8 file)
/// 3. Compiled-in `INDEX_HTML`
///
/// Returns `(html, is_overridden)`.
fn load_ui_html(app_data_dir: &Path) -> (String, bool) {
    load_ui_html_with_overrides(app_data_dir, cfg!(debug_assertions), dev_ui_path())
}

fn load_ui_html_with_overrides(
    app_data_dir: &Path,
    allow_overrides: bool,
    dev_ui: Option<PathBuf>,
) -> (String, bool) {
    if !allow_overrides {
        return (assemble_desktop_html(INDEX_HTML), false);
    }

    let mut overridden = false;
    let base_html = dev_ui
        .and_then(|path| std::fs::read_to_string(&path).ok())
        .inspect(|_| overridden = true)
        .or_else(|| {
            std::fs::read_to_string(app_data_dir.join(UI_OVERRIDE_FILENAME))
                .ok()
                .inspect(|_| overridden = true)
        })
        .unwrap_or_else(|| INDEX_HTML.to_string());

    let assembled = assemble_desktop_html(&base_html);

    let custom_css = std::fs::read_to_string(app_data_dir.join(CUSTOM_CSS_FILENAME))
        .ok()
        .filter(|css| !css.trim().is_empty());
    if custom_css.is_some() {
        overridden = true;
    }

    (
        compose_ui_html(&assembled, custom_css.as_deref()),
        overridden,
    )
}

type FileFingerprint = (bool, u64, Option<SystemTime>);

fn file_fingerprint(path: &Path) -> FileFingerprint {
    match std::fs::metadata(path) {
        Ok(meta) => (true, meta.len(), meta.modified().ok()),
        Err(_) => (false, 0, None),
    }
}

/// Poll watched UI override files (`RHM_DEV_UI`, `ui-override.html`, `custom.css`)
/// every 300ms and emit `UserEvent::ReloadUi` whenever any fingerprint changes.
/// Disabled in release builds.
fn spawn_ui_watcher(app_data_dir: PathBuf, proxy: EventLoopProxy<UserEvent>) {
    if !cfg!(debug_assertions) {
        return;
    }
    let mut watched: Vec<PathBuf> = Vec::with_capacity(3);
    if let Some(dev_path) = dev_ui_path() {
        watched.push(dev_path);
    }
    let override_path = app_data_dir.join(UI_OVERRIDE_FILENAME);
    if !watched.iter().any(|p| p == &override_path) {
        watched.push(override_path);
    }
    let css_path = app_data_dir.join(CUSTOM_CSS_FILENAME);
    if !watched.iter().any(|p| p == &css_path) {
        watched.push(css_path);
    }

    std::thread::spawn(move || {
        let mut last: Vec<FileFingerprint> = watched.iter().map(|p| file_fingerprint(p)).collect();
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let current: Vec<FileFingerprint> =
                watched.iter().map(|p| file_fingerprint(p)).collect();
            if current != last {
                last = current;
                if proxy.send_event(UserEvent::ReloadUi).is_err() {
                    break;
                }
            }
        }
    });
}

struct SingleInstanceGuard {
    _file: std::fs::File,
}

/// Acquires an exclusive, OS-enforced advisory lock on `<app_data_dir>/rhm-desktop.instance.lock`.
///
/// Uses `File::try_lock()` (`flock(LOCK_EX | LOCK_NB)` on Unix, `LockFileEx` on Windows), which is
/// atomic across concurrent launches and automatically released by the kernel on process exit.
fn acquire_single_instance(app_data_dir: &Path) -> Option<SingleInstanceGuard> {
    use std::io::Write;

    let _ = std::fs::create_dir_all(app_data_dir);
    let lock_path = app_data_dir.join("rhm-desktop.instance.lock");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;

    if file.try_lock().is_err() {
        return None;
    }

    // Best-effort PID record for diagnostics; keep the lockfile on disk across exits
    // (unlinking a flock'd file introduces an inode race between concurrent openers).
    let _ = file.set_len(0);
    let _ = write!(file, "{}", std::process::id());
    let _ = std::fs::remove_file(app_data_dir.join("rhm-desktop.instance.sock"));

    Some(SingleInstanceGuard { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_ui_html_injects_custom_css_before_head_close() {
        let base = "<!doctype html><html><head><title>RHM</title></head><body>hi</body></html>";
        let css = "body { background: #111; }";
        let out = compose_ui_html(base, Some(css));
        let expected_tag = "<style id=\"rhm-custom-css\">\nbody { background: #111; }\n</style>";
        let tag_pos = out.find(expected_tag).expect("custom CSS tag injected");
        let head_close = out.find("</head>").expect("</head> preserved");
        assert!(tag_pos < head_close, "style tag must precede </head>");
        assert!(out.contains("<body>hi</body>"));
    }

    #[test]
    fn compose_ui_html_preserves_html_when_custom_css_is_none_or_blank() {
        let base = "<html><head></head><body>ok</body></html>";
        assert_eq!(compose_ui_html(base, None), base);
        assert_eq!(compose_ui_html(base, Some("   \n\t ")), base);
    }

    #[test]
    fn compose_ui_html_prepends_when_head_close_missing() {
        let base = "<div>minimal</div>";
        let css = "div { color: teal; }";
        let out = compose_ui_html(base, Some(css));
        assert!(out.starts_with("<style id=\"rhm-custom-css\">\ndiv { color: teal; }\n</style>\n"));
        assert!(out.ends_with(base));
    }

    #[test]
    fn assembled_index_html_has_no_leftover_shared_ui_placeholders() {
        let html = assemble_desktop_html(INDEX_HTML);
        for placeholder in [
            "__SHARED_CSS__",
            "__ORCHESTRATOR_HTML__",
            "__CUSTOM_CLI_MODAL_HTML__",
            "__LOGS_HTML__",
            "__MCP_CARD_HTML__",
            "__CONNECT_MODAL_HTML__",
            "__QR_MODAL_HTML__",
            "__THEME_MODAL_HTML__",
            "__UPDATE_BAR_HTML__",
            "__SHARED_UI_JS__",
            "__CONNECT_2FA_HIDDEN__",
            "__CONNECT_HTTP_URL__",
            "__CONNECT_SSE_URL__",
        ] {
            assert!(
                !html.contains(placeholder),
                "leftover placeholder {placeholder} in assembled desktop HTML"
            );
        }
        assert!(html.contains("--primary: #80CBC4;"));
        assert!(html.contains("id=\"mcpCredentialsCard\""));
        assert!(html.contains("id=\"btnMcpEndpointHelp\""));
        assert!(html.contains("id=\"btnRegenerateToken\""));
        assert!(html.contains("id=\"connectModal\""));
        assert!(html.contains("id=\"qrModal\""));
        assert!(html.contains("id=\"orchHarnessesList\""));
        assert!(html.contains("id=\"customCliModal\""));
        assert!(html.contains("id=\"logsList\""));
        assert!(html.contains("function renderMcpCredentials"));
        assert!(html.contains("function openConnectModal"));
        assert!(html.contains("set = new Set(visible);"));
    }

    #[test]
    fn single_instance_lock_prevents_duplicate_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "rhm-desktop-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let guard = acquire_single_instance(&dir).expect("first instance acquires lock");
        assert!(
            acquire_single_instance(&dir).is_none(),
            "second instance must be rejected while lock is held"
        );
        drop(guard);
        let guard2 = acquire_single_instance(&dir).expect("lock available after drop");
        drop(guard2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_instance_lock_is_atomic_under_concurrent_contention() {
        let dir = std::env::temp_dir().join(format!(
            "rhm-desktop-race-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let guard = acquire_single_instance(&dir);
                    // Hold briefly so all racing threads observe contention.
                    std::thread::sleep(Duration::from_millis(25));
                    guard.is_some()
                })
            })
            .collect();

        let winners = handles
            .into_iter()
            .map(|h| h.join().expect("thread joined"))
            .filter(|&won| won)
            .count();
        assert_eq!(
            winners, 1,
            "exactly one concurrent caller must win the lock"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_ui_html_escapes_style_close_tags() {
        let base = "<html><head></head><body>ok</body></html>";
        let css = "body{} </style><script>alert(1)</script> </STYLE> </StYlE > </sty</stylele>";
        let out = compose_ui_html(base, Some(css));
        assert!(
            !out.to_ascii_lowercase().contains("</style><script>"),
            "injected </style> must be escaped: {out}"
        );
        // Only the wrapper's own closing </style> tag should remain.
        assert_eq!(
            out.to_ascii_lowercase().matches("</style").count(),
            1,
            "only the outer </style> tag may remain: {out}"
        );
        assert!(out.contains(r"\3c /style"));
    }

    #[test]
    fn load_ui_html_gates_overrides_when_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "rhm-desktop-ui-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let dev_file = dir.join("dev-ui.html");
        std::fs::write(
            &dev_file,
            "<html><head></head><body>DEV_UI_SENTINEL</body></html>",
        )
        .expect("write dev file");
        std::fs::write(
            dir.join(UI_OVERRIDE_FILENAME),
            "<html><head></head><body>OVERRIDE_SENTINEL</body></html>",
        )
        .expect("write override file");
        std::fs::write(dir.join(CUSTOM_CSS_FILENAME), "body { color: #123456; }")
            .expect("write custom css");

        let (release_html, release_overridden) =
            load_ui_html_with_overrides(&dir, false, Some(dev_file.clone()));
        assert!(!release_overridden);
        assert!(!release_html.contains("DEV_UI_SENTINEL"));
        assert!(!release_html.contains("OVERRIDE_SENTINEL"));
        assert!(!release_html.contains("rhm-custom-css"));

        let (debug_html, debug_overridden) =
            load_ui_html_with_overrides(&dir, true, Some(dev_file));
        assert!(debug_overridden);
        assert!(debug_html.contains("DEV_UI_SENTINEL"));
        assert!(debug_html.contains("rhm-custom-css"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn webview_navigation_allows_only_app_and_loopback_urls() {
        assert!(is_allowed_webview_navigation("about:blank"));
        assert!(is_allowed_webview_navigation("ABOUT:BLANK"));
        assert!(is_allowed_webview_navigation("http://127.0.0.1:18096/mcp"));
        assert!(is_allowed_webview_navigation("http://localhost:18096/"));
        assert!(is_allowed_webview_navigation("http://[::1]:18096/health"));
        assert!(is_allowed_webview_navigation(
            "https://wry.localhost/index.html"
        ));

        assert!(!is_allowed_webview_navigation("https://example.com"));
        assert!(!is_allowed_webview_navigation("http://localhost.evil.com/"));
        assert!(!is_allowed_webview_navigation("http://127.0.0.1.evil.com/"));
        assert!(!is_allowed_webview_navigation("http://localhost@evil.com/"));
        assert!(!is_allowed_webview_navigation("http://localhost:bad/"));
        assert!(!is_allowed_webview_navigation("http://[::1]:bad/"));
        assert!(!is_allowed_webview_navigation("file:///C:/Windows/win.ini"));
        assert!(!is_allowed_webview_navigation("javascript:alert(1)"));
        assert!(!is_allowed_webview_navigation(
            "data:text/html,<script>alert(1)</script>"
        ));

        let allow_once = AtomicBool::new(true);
        assert!(is_allowed_webview_navigation_with_internal_html(
            "about:blank",
            &allow_once
        ));
        assert!(allow_once.load(Ordering::Acquire));
        assert!(is_allowed_webview_navigation_with_internal_html(
            "data:text/html;charset=utf-8;base64,PGh0bWw+PC9odG1sPg==",
            &allow_once
        ));
        assert!(!allow_once.load(Ordering::Acquire));
        assert!(!is_allowed_webview_navigation_with_internal_html(
            "data:text/html,<script>alert(1)</script>",
            &allow_once
        ));
        assert!(!is_allowed_webview_navigation_with_internal_html(
            "https://example.com",
            &AtomicBool::new(true)
        ));
    }

    #[test]
    fn webview2_data_dir_prefers_local_app_data() {
        use std::ffi::OsStr;
        let dir = webview2_data_dir_from(
            Some(OsStr::new(r"C:\Users\Test\AppData\Local")),
            Some(OsStr::new(r"C:\Users\Test\AppData\Roaming")),
        )
        .expect("resolved data dir");
        assert_eq!(
            dir,
            PathBuf::from(r"C:\Users\Test\AppData\Local")
                .join("RemoteHarnessMCP")
                .join("WebView2")
        );
        assert!(webview2_data_dir_from(Some(OsStr::new("")), None).is_none());
    }

    #[test]
    fn windows_rundll32_path_uses_system_root_when_present() {
        use std::ffi::OsStr;
        assert_eq!(
            windows_rundll32_path(Some(OsStr::new(r"C:\Windows"))),
            PathBuf::from(r"C:\Windows")
                .join("System32")
                .join("rundll32.exe")
        );
        assert_eq!(windows_rundll32_path(None), PathBuf::from("rundll32.exe"));
        assert_eq!(
            windows_rundll32_path(Some(OsStr::new(""))),
            PathBuf::from("rundll32.exe")
        );
    }

    #[test]
    fn safe_browser_url_validation_accepts_valid_and_rejects_unsafe() {
        assert!(is_safe_browser_url("https://login.tailscale.com/admin/dns"));
        assert!(is_safe_browser_url(
            "https://login.tailscale.com/a/abc123?device=machine"
        ));
        assert!(is_safe_browser_url("https://example.com/a%20b"));
        assert!(is_safe_browser_url("http://127.0.0.1:18096/health"));
        assert!(is_safe_browser_url("https://example.com/a?b=1&c=2"));

        assert!(!is_safe_browser_url(""));
        assert!(!is_safe_browser_url("javascript:alert(1)"));
        assert!(!is_safe_browser_url("ftp://example.com/x"));
        assert!(!is_safe_browser_url("HTTPS://EXAMPLE.COM/x"));
        assert!(!is_safe_browser_url("https:///no-host"));
        assert!(!is_safe_browser_url("https://localhost/x"));
        assert!(!is_safe_browser_url("https://./x"));
        assert!(!is_safe_browser_url("https://user@example.com/"));
        assert!(!is_safe_browser_url("https://example.com:bad/x"));
        assert!(!is_safe_browser_url("https://example.com/a b"));
        assert!(!is_safe_browser_url("https://example.com/a\"b"));
        assert!(!is_safe_browser_url(
            "https://example.com/<script>alert(1)</script>"
        ));
        assert!(!is_safe_browser_url("https://example.com/a\\b"));
        assert!(!is_safe_browser_url("https://example.com/a|calc"));
        assert!(!is_safe_browser_url("https://example.com/a`calc`"));
        assert!(!is_safe_browser_url("https://example.com/^&calc"));
        assert!(!is_safe_browser_url("https://example.com/%VAR%"));
        assert!(!is_safe_browser_url("https://example.com/\u{7}/x"));
        assert!(!is_safe_browser_url("https://example.com/\u{202e}/x"));
        assert!(!is_safe_browser_url("https://example.com/%zz"));
        assert!(!is_safe_browser_url("https://example.com/a%4"));
    }
}
