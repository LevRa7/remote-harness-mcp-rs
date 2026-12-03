#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod desktop_app;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use rhm_desktop::{config, controller, icon, ipc, qr, state};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()
        .ok();

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        desktop_app::run()
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        eprintln!(
            "rhm-desktop is a native Windows, Linux & macOS GUI & system tray app. \
             Use `rhm-node` CLI on this platform."
        );
        Ok(())
    }
}
