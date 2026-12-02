//! Native Windows GUI & System Tray event loop (`tao` + `wry` WebView2 + `tray-icon`).

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{
    Icon as TrayIconImage, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};
use wry::WebViewBuilder;

use crate::config::DesktopConfig;
use crate::controller::{CommandOutcome, NodeController};
use crate::icon::{generate_rgba_icon, ICON_SIZE};
use crate::ipc::{parse_command, UiCommand};
use crate::state::NodeStatus;

const INDEX_HTML: &str = include_str!("ui/index.html");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug)]
enum UserEvent {
    StateUpdated,
    IpcMessage(String),
    TrayMenu(MenuId),
    TrayLeftClick,
    Toast(String),
}

pub fn run() -> anyhow::Result<()> {
    let config = DesktopConfig::load();
    let auto_start = config.auto_start;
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

    // Native Window
    let win_rgba = generate_rgba_icon(NodeStatus::Stopped);
    let win_icon = WindowIcon::from_rgba(win_rgba, ICON_SIZE, ICON_SIZE).ok();
    let window = WindowBuilder::new()
        .with_title("Remote Harness MCP")
        .with_inner_size(LogicalSize::new(920.0, 740.0))
        .with_min_inner_size(LogicalSize::new(720.0, 580.0))
        .with_window_icon(win_icon)
        .build(&event_loop)?;

    // WebView2
    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_background_color((0x0E, 0x14, 0x14, 0xFF))
        .with_html(INDEX_HTML)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::IpcMessage(req.into_body()));
        })
        .build(&window)?;

    // Windows System Tray Menu
    let tray_menu = Menu::new();
    let item_show_hide = MenuItem::new("Show / Hide Remote Harness", true, None);
    let item_status = MenuItem::new("Status: STOPPED", false, None);
    let item_pause = MenuItem::new("Pause", false, None);
    let item_mode = MenuItem::new("Mode: Full access", true, None);
    let item_copy_mcp = MenuItem::new("Copy MCP Endpoint", true, None);
    let item_restart = MenuItem::new("Restart Node", true, None);
    let item_quit = MenuItem::new("Quit", true, None);

    tray_menu.append(&item_show_hide)?;
    tray_menu.append(&PredefinedMenuItem::separator())?;
    tray_menu.append(&item_status)?;
    tray_menu.append(&item_pause)?;
    tray_menu.append(&item_mode)?;
    tray_menu.append(&item_copy_mcp)?;
    tray_menu.append(&item_restart)?;
    tray_menu.append(&PredefinedMenuItem::separator())?;
    tray_menu.append(&item_quit)?;

    let tray_rgba = generate_rgba_icon(NodeStatus::Stopped);
    let tray_icon_img = TrayIconImage::from_rgba(tray_rgba, ICON_SIZE, ICON_SIZE)?;
    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("Remote Harness MCP")
        .with_icon(tray_icon_img)
        .build()?;

    // Forward tray menu & icon click events into the tao event loop.
    {
        let proxy = proxy.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = proxy.send_event(UserEvent::TrayMenu(event.id));
        }));
    }
    {
        let proxy = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = proxy.send_event(UserEvent::TrayLeftClick);
            }
        }));
    }

    if auto_start {
        controller.start_node();
    }

    let mut last_tray_status = NodeStatus::Stopped;
    let mut last_opened_auth_url: Option<String> = None;
    let id_show_hide = item_show_hide.id().clone();
    let id_pause = item_pause.id().clone();
    let id_mode = item_mode.id().clone();
    let id_copy_mcp = item_copy_mcp.id().clone();
    let id_restart = item_restart.id().clone();
    let id_quit = item_quit.id().clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Closing the window minimizes to system tray instead of exiting.
                window.set_visible(false);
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

                // Update tray menu items
                item_status.set_text(format!("Status: {}", snap.status_label));
                let can_pause = matches!(snap.status, NodeStatus::Online | NodeStatus::Paused);
                item_pause.set_enabled(can_pause);
                item_pause.set_text(if snap.paused { "Resume" } else { "Pause" });
                item_mode.set_text(if snap.read_only {
                    "Mode: Read-only (click for Full)"
                } else {
                    "Mode: Full access (click for Read-only)"
                });

                if snap.status != last_tray_status {
                    last_tray_status = snap.status;
                    let rgba = generate_rgba_icon(snap.status);
                    if let Ok(icon) = TrayIconImage::from_rgba(rgba.clone(), ICON_SIZE, ICON_SIZE) {
                        let _ = tray_icon.set_icon(Some(icon));
                    }
                    if let Ok(win_ic) = WindowIcon::from_rgba(rgba, ICON_SIZE, ICON_SIZE) {
                        window.set_window_icon(Some(win_ic));
                    }
                    let _ = tray_icon
                        .set_tooltip(Some(format!("Remote Harness MCP — {}", snap.status_label)));
                }

                // Auto-open Tailscale login URL in browser once per unique auth URL
                // so first-run setup immediately guides the user through authorization.
                if let Some(ref auth_url) = snap.tailscale_auth_url {
                    if last_opened_auth_url.as_deref() != Some(auth_url.as_str()) {
                        last_opened_auth_url = Some(auth_url.clone());
                        open_url_in_browser(auth_url);
                    }
                } else {
                    last_opened_auth_url = None;
                }

                // Push state JSON to WebView2
                if let Ok(json) = serde_json::to_string(&snap) {
                    let script =
                        format!("window.__rhmUpdateState && window.__rhmUpdateState({json});");
                    let _ = webview.evaluate_script(&script);
                }
            }

            Event::UserEvent(UserEvent::Toast(msg)) => {
                if let Ok(encoded) = serde_json::to_string(&msg) {
                    let script = format!("window.__rhmToast && window.__rhmToast({encoded});");
                    let _ = webview.evaluate_script(&script);
                }
            }

            Event::UserEvent(UserEvent::IpcMessage(raw)) => match parse_command(&raw) {
                Ok(cmd) => match controller.handle_command(cmd) {
                    CommandOutcome::Handled => {}
                    CommandOutcome::PickWorkspace => {
                        let ctrl = Arc::clone(&controller);
                        let proxy = proxy.clone();
                        let current = ctrl.snapshot().workspace;
                        std::thread::spawn(move || {
                            let mut dialog =
                                rfd::FileDialog::new().set_title("Select Workspace Folder");
                            let cur_path = std::path::PathBuf::from(&current);
                            if cur_path.is_dir() {
                                dialog = dialog.set_directory(cur_path);
                            }
                            if let Some(folder) = dialog.pick_folder() {
                                let chosen = folder.to_string_lossy().into_owned();
                                let _ =
                                    ctrl.handle_command(UiCommand::SetWorkspace { path: chosen });
                                let _ = proxy
                                    .send_event(UserEvent::Toast("Workspace updated".to_string()));
                            }
                        });
                    }
                    CommandOutcome::CopyText { label, text } => {
                        if let Err(err) = copy_to_clipboard(&text) {
                            controller.push_log("WARN", format!("Clipboard error: {err}"));
                            let _ = proxy
                                .send_event(UserEvent::Toast(format!("Failed to copy {label}")));
                        }
                    }
                    CommandOutcome::OpenUrl { url } => {
                        open_url_in_browser(&url);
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
                    let endpoint = controller.snapshot().mcp_endpoint;
                    if copy_to_clipboard(&endpoint).is_ok() {
                        let _ =
                            proxy.send_event(UserEvent::Toast("MCP Endpoint copied".to_string()));
                    }
                } else if id == id_restart {
                    let _ = controller.handle_command(UiCommand::RestartNode);
                } else if id == id_quit {
                    controller.shutdown_blocking();
                    *control_flow = ControlFlow::Exit;
                }
            }

            _ => {}
        }
    });
}

fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_text(text.to_string())?;
    Ok(())
}

fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}
