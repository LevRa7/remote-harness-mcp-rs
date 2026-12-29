#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod desktop_app;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use rhm_desktop::{config, controller, icon, ipc, logging, qr, state};

fn main() -> anyhow::Result<()> {
    let log_path = rhm_desktop::logging::init_desktop_logging();
    tracing::info!(path = %log_path.display(), "Persistent file logging initialized");

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        let res = desktop_app::run();
        match &res {
            Ok(()) => tracing::info!(
                "=== rhm-desktop exiting cleanly (pid={}) ===",
                std::process::id()
            ),
            Err(err) => tracing::error!(
                "=== rhm-desktop exited with error (pid={}): {err:#} ===",
                std::process::id()
            ),
        }
        res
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
