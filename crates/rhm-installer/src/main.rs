#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::Result;
use clap::Parser;

use rhm_installer::cli::Cli;
use rhm_installer::config::{default_install_dir, InstallOptions};
use rhm_installer::engine::{default_hooks, run_install, run_uninstall};
use rhm_installer::gui::run_gui;

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.silent {
        let hooks = default_hooks();
        if cli.uninstall {
            let install_dir = resolve_uninstall_dir(&cli);
            let res = run_uninstall(&install_dir, hooks.as_ref(), |ev| {
                println!("[{:>3}%] {}: {:?}", ev.percent, ev.label, ev.status);
            })?;
            println!("Uninstalled Remote Harness MCP from {}", res.install_dir);
        } else {
            let options = InstallOptions::from_cli(&cli);
            let res = run_install(&options, hooks.as_ref(), |ev| {
                println!("[{:>3}%] {}: {:?}", ev.percent, ev.label, ev.status);
            })?;
            println!(
                "Installed Remote Harness MCP v{} to {}",
                res.version, res.install_dir
            );
            if options.launch_after {
                let _ = hooks.launch_installed_app(&options.install_dir);
            }
        }
        return Ok(());
    }

    run_gui(cli)
}

fn resolve_uninstall_dir(cli: &Cli) -> std::path::PathBuf {
    if let Some(ref dir) = cli.install_dir {
        return dir.clone();
    }
    #[cfg(windows)]
    if let Some(loc) = rhm_installer::win_sys::registered_install_location() {
        return loc;
    }
    default_install_dir()
}
