#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod desktop_app;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use rhm_desktop::{config, controller, icon, ipc, logging, qr, state};

fn should_run_cli() -> bool {
    let mut args = std::env::args_os();
    if let Some(arg0) = args.next() {
        let stem = std::path::Path::new(&arg0)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        if matches!(stem.as_deref(), Some("rhm-node") | Some("rhm")) {
            return true;
        }
    }
    args.next().is_some()
}

fn main() -> anyhow::Result<()> {
    if should_run_cli() {
        #[cfg(windows)]
        {
            // Only attach to the parent console when stdout is not already
            // redirected to a pipe or file; otherwise AttachConsole would
            // overwrite redirected handles when invoked via `rhm.cmd`.
            const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
            const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
            const FILE_TYPE_UNKNOWN: u32 = 0x0000;
            extern "system" {
                fn AttachConsole(dwProcessId: u32) -> i32;
                fn GetStdHandle(nStdHandle: u32) -> isize;
                fn GetFileType(hFile: isize) -> u32;
            }
            unsafe {
                let stdout_handle = GetStdHandle(STD_OUTPUT_HANDLE);
                let stdout_type = if stdout_handle == 0 || stdout_handle == -1 {
                    FILE_TYPE_UNKNOWN
                } else {
                    GetFileType(stdout_handle)
                };
                if stdout_type == FILE_TYPE_UNKNOWN {
                    let _ = AttachConsole(ATTACH_PARENT_PROCESS);
                }
            }
        }
        if let Err(err) = rhm_node::cli::run_cli() {
            eprintln!("error: {err:#}");
            std::process::exit(1);
        }
        return Ok(());
    }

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
