#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod win_app;

#[cfg(windows)]
pub use rhm_desktop::{config, controller, icon, ipc, qr, state};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init()
        .ok();

    #[cfg(windows)]
    {
        win_app::run()
    }

    #[cfg(not(windows))]
    {
        eprintln!(
            "rhm-desktop is a native Windows GUI & system tray app. \
             Use `rhm-node` CLI on this platform."
        );
        Ok(())
    }
}
