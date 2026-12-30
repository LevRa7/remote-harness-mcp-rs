use std::path::PathBuf;

use clap::Parser;

/// Native Windows GUI & CLI installer/uninstaller for Remote Harness MCP.
#[derive(Debug, Clone, Parser, PartialEq, Eq)]
#[command(
    name = "rhm-installer",
    version,
    about = "Install, repair, or uninstall Remote Harness MCP for Windows"
)]
pub struct Cli {
    /// Run in uninstall mode (removes binaries, shortcuts, PATH, autostart, and registry entry).
    #[arg(long)]
    pub uninstall: bool,

    /// Run headlessly without opening the GUI window (for automation, CI, or Add/Remove Programs).
    #[arg(long)]
    pub silent: bool,

    /// Override the installation directory (defaults to %LOCALAPPDATA%\RemoteHarnessMCP).
    #[arg(long, value_name = "PATH")]
    pub install_dir: Option<PathBuf>,

    /// Do not add the install directory to the User PATH environment variable.
    #[arg(long)]
    pub no_path: bool,

    /// Do not create Start Menu or Desktop shortcuts.
    #[arg(long)]
    pub no_shortcuts: bool,

    /// Do not register Remote Harness MCP to start with Windows.
    #[arg(long)]
    pub no_autostart: bool,

    /// Do not launch Remote Harness MCP after installation completes.
    #[arg(long)]
    pub no_launch: bool,

    /// Optional directory containing pre-built binaries to copy instead of searching beside the installer.
    #[arg(long, value_name = "DIR")]
    pub source_dir: Option<PathBuf>,

    /// Disable GitHub Release fallback download when binaries are not found locally.
    #[arg(long)]
    pub offline: bool,

    /// Opt-in: install the virtual peripheral (HID) input driver & broker service (requires UAC).
    #[arg(long)]
    pub install_hid_driver: bool,
}

impl Cli {
    pub fn parse_from_args<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(itr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_gui_install() {
        let cli = Cli::parse_from_args(["rhm-installer"]).unwrap();
        assert!(!cli.uninstall);
        assert!(!cli.silent);
        assert!(cli.install_dir.is_none());
        assert!(!cli.no_path);
        assert!(!cli.no_shortcuts);
        assert!(!cli.no_autostart);
        assert!(!cli.no_launch);
        assert!(!cli.offline);
    }

    #[test]
    fn parses_silent_install_with_dir() {
        let cli = Cli::parse_from_args([
            "rhm-installer",
            "--install-dir",
            r"C:\Tools\RHM",
            "--silent",
            "--no-launch",
            "--offline",
        ])
        .unwrap();
        assert!(!cli.uninstall);
        assert!(cli.silent);
        assert_eq!(cli.install_dir, Some(PathBuf::from(r"C:\Tools\RHM")));
        assert!(cli.no_launch);
        assert!(cli.offline);
    }

    #[test]
    fn parses_uninstall_silent_mode() {
        let cli = Cli::parse_from_args(["rhm-installer", "--uninstall", "--silent"]).unwrap();
        assert!(cli.uninstall);
        assert!(cli.silent);
        assert!(cli.install_dir.is_none());
    }

    #[test]
    fn parses_all_opt_out_flags() {
        let cli = Cli::parse_from_args([
            "rhm-installer",
            "--no-path",
            "--no-shortcuts",
            "--no-autostart",
            "--no-launch",
        ])
        .unwrap();
        assert!(cli.no_path);
        assert!(cli.no_shortcuts);
        assert!(cli.no_autostart);
        assert!(cli.no_launch);
    }
}
