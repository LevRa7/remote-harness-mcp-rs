use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli::Cli;

pub const APP_NAME: &str = "Remote Harness MCP";
pub const APP_KEY: &str = "RemoteHarnessMCP";
pub const PUBLISHER: &str = "LevRa7";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_REPO: &str = "LevRa7/remote-harness-mcp-rs";
pub const MANIFEST_FILENAME: &str = ".rhm-install-manifest.json";
pub const UNINSTALLER_FILENAME: &str = "rhm-uninstall.exe";
pub const CLI_SHIM_FILENAME: &str = "rhm.cmd";
pub const NODE_SHIM_FILENAME: &str = "rhm-node.cmd";

/// Binaries managed by the installer. `rhm-desktop.exe` is required (multi-call GUI + CLI/node);
/// the rest are optional companions or legacy artifacts cleaned up on uninstall.
pub const PRIMARY_BINARY: &str = "rhm-desktop.exe";
pub const OPTIONAL_BINARIES: &[&str] = &[
    "rhm-input-broker.exe",
    "rhm-node.exe",
    "tsfunnel.dll",
    "rhm-node.cmd",
];

/// High-level installer operation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    Install,
    Repair,
    Uninstall,
}

/// Wizard step identifiers matching the GUI pill bar and state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WizardStep {
    Welcome,
    Options,
    Installing,
    Complete,
    UninstallConfirm,
    Uninstalling,
    Uninstalled,
}

/// Pure wizard state machine for step navigation & validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WizardState {
    pub step: WizardStep,
    pub mode: InstallMode,
    pub existing_installed: bool,
}

impl WizardState {
    pub fn new(existing_installed: bool, uninstall_requested: bool) -> Self {
        if uninstall_requested {
            Self {
                step: WizardStep::UninstallConfirm,
                mode: InstallMode::Uninstall,
                existing_installed,
            }
        } else {
            Self {
                step: WizardStep::Welcome,
                mode: if existing_installed {
                    InstallMode::Repair
                } else {
                    InstallMode::Install
                },
                existing_installed,
            }
        }
    }

    pub fn advance(&mut self) -> Result<WizardStep, &'static str> {
        let next = match self.step {
            WizardStep::Welcome => WizardStep::Options,
            WizardStep::Options => WizardStep::Installing,
            WizardStep::Installing => WizardStep::Complete,
            WizardStep::UninstallConfirm => WizardStep::Uninstalling,
            WizardStep::Uninstalling => WizardStep::Uninstalled,
            WizardStep::Complete | WizardStep::Uninstalled => {
                return Err("already at terminal step");
            }
        };
        self.step = next;
        Ok(next)
    }

    pub fn back(&mut self) -> Result<WizardStep, &'static str> {
        let prev = match self.step {
            WizardStep::Options => WizardStep::Welcome,
            WizardStep::UninstallConfirm if self.existing_installed => {
                self.mode = InstallMode::Repair;
                WizardStep::Welcome
            }
            _ => return Err("cannot go back from current step"),
        };
        self.step = prev;
        Ok(prev)
    }

    pub fn enter_uninstall(&mut self) -> Result<WizardStep, &'static str> {
        match self.step {
            WizardStep::Welcome | WizardStep::Options => {
                self.mode = InstallMode::Uninstall;
                self.step = WizardStep::UninstallConfirm;
                Ok(self.step)
            }
            _ => Err("cannot switch to uninstall from current step"),
        }
    }
}

/// User-configurable options selected in Step 2 (or via CLI flags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub add_to_path: bool,
    pub create_shortcuts: bool,
    pub autostart_tray: bool,
    pub launch_after: bool,
    pub install_hid_driver: bool,
    pub source_dir: Option<PathBuf>,
    pub allow_download: bool,
}

impl InstallOptions {
    pub fn from_cli(cli: &Cli) -> Self {
        Self {
            install_dir: cli.install_dir.clone().unwrap_or_else(default_install_dir),
            add_to_path: !cli.no_path,
            create_shortcuts: !cli.no_shortcuts,
            autostart_tray: !cli.no_autostart,
            launch_after: !cli.no_launch && !cli.silent,
            install_hid_driver: cli.install_hid_driver,
            source_dir: cli.source_dir.clone(),
            allow_download: !cli.offline,
        }
    }
}

/// Information about a previously installed copy detected on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingInstall {
    pub install_dir: PathBuf,
    pub version: String,
    pub installed_files: Vec<String>,
    #[serde(default)]
    pub installed_hid_driver: bool,
}

/// Persisted manifest written to `<install_dir>/.rhm-install-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallManifest {
    pub app_name: String,
    pub version: String,
    pub install_dir: String,
    pub installed_files: Vec<String>,
    pub added_to_path: bool,
    pub created_shortcuts: bool,
    pub registered_autostart: bool,
    #[serde(default)]
    pub installed_hid_driver: bool,
}

/// Concrete step inside an install or uninstall execution plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub label: String,
    pub enabled: bool,
}

/// Full install plan generated before execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallPlan {
    pub mode: InstallMode,
    pub install_dir: PathBuf,
    pub version: String,
    pub steps: Vec<PlanStep>,
}

/// Full uninstall plan generated before execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallPlan {
    pub install_dir: PathBuf,
    pub steps: Vec<PlanStep>,
}

/// Returns the default per-user install directory (`%LOCALAPPDATA%\RemoteHarnessMCP`),
/// requiring no UAC elevation.
pub fn default_install_dir() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return PathBuf::from(local_app_data).join(APP_KEY);
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join(APP_KEY);
        }
    }
    PathBuf::from(APP_KEY)
}

/// Detects an existing installation in `dir` via manifest or primary binary presence.
pub fn detect_existing_install(dir: &Path) -> Option<ExistingInstall> {
    let manifest_path = dir.join(MANIFEST_FILENAME);
    if manifest_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&manifest_path) {
            if let Ok(manifest) = serde_json::from_str::<InstallManifest>(&raw) {
                return Some(ExistingInstall {
                    install_dir: dir.to_path_buf(),
                    version: manifest.version,
                    installed_files: manifest.installed_files,
                    installed_hid_driver: manifest.installed_hid_driver,
                });
            }
        }
    }

    let primary = dir.join(PRIMARY_BINARY);
    let legacy_node = dir.join("rhm-node.exe");
    if primary.is_file() || legacy_node.is_file() {
        let mut files = Vec::new();
        if primary.is_file() {
            files.push(PRIMARY_BINARY.to_string());
        }
        for opt in OPTIONAL_BINARIES {
            if dir.join(opt).is_file() {
                files.push((*opt).to_string());
            }
        }
        return Some(ExistingInstall {
            install_dir: dir.to_path_buf(),
            version: "unknown".to_string(),
            installed_files: files,
            installed_hid_driver: false,
        });
    }

    None
}

/// Builds a deterministic install plan from the chosen options and existing state.
pub fn build_install_plan(
    options: &InstallOptions,
    existing: Option<&ExistingInstall>,
) -> InstallPlan {
    let mode = if existing.is_some() {
        InstallMode::Repair
    } else {
        InstallMode::Install
    };

    let steps = vec![
        PlanStep {
            id: "prepare".to_string(),
            label: "Preparing installation directory".to_string(),
            enabled: true,
        },
        PlanStep {
            id: "binaries".to_string(),
            label: "Installing rhm-node, tsfunnel & desktop binaries".to_string(),
            enabled: true,
        },
        PlanStep {
            id: "path".to_string(),
            label: "Updating User PATH environment variable".to_string(),
            enabled: options.add_to_path,
        },
        PlanStep {
            id: "shortcuts".to_string(),
            label: "Creating Start Menu & Desktop shortcuts".to_string(),
            enabled: options.create_shortcuts,
        },
        PlanStep {
            id: "hid_driver".to_string(),
            label: "Installing virtual peripheral (HID) driver & broker service".to_string(),
            enabled: options.install_hid_driver,
        },
        PlanStep {
            id: "register".to_string(),
            label: "Registering Windows Uninstaller & Tray autostart".to_string(),
            enabled: true,
        },
    ];

    InstallPlan {
        mode,
        install_dir: options.install_dir.clone(),
        version: APP_VERSION.to_string(),
        steps,
    }
}

/// Builds a deterministic uninstall plan for `install_dir`.
pub fn build_uninstall_plan(install_dir: &Path) -> UninstallPlan {
    UninstallPlan {
        install_dir: install_dir.to_path_buf(),
        steps: vec![
            PlanStep {
                id: "stop_processes".to_string(),
                label: "Stopping running Remote Harness processes".to_string(),
                enabled: true,
            },
            PlanStep {
                id: "hid_driver".to_string(),
                label: "Removing virtual peripheral (HID) driver & broker service".to_string(),
                enabled: true,
            },
            PlanStep {
                id: "shortcuts".to_string(),
                label: "Removing Start Menu & Desktop shortcuts".to_string(),
                enabled: true,
            },
            PlanStep {
                id: "registry".to_string(),
                label: "Removing autostart & Add/Remove Programs entries".to_string(),
                enabled: true,
            },
            PlanStep {
                id: "path".to_string(),
                label: "Cleaning User PATH environment variable".to_string(),
                enabled: true,
            },
            PlanStep {
                id: "files".to_string(),
                label: "Removing installed binaries and manifest".to_string(),
                enabled: true,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_plan_marks_mode_and_toggles() {
        let opts = InstallOptions {
            install_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\RemoteHarnessMCP"),
            add_to_path: false,
            create_shortcuts: true,
            autostart_tray: true,
            launch_after: true,
            install_hid_driver: false,
            source_dir: None,
            allow_download: false,
        };

        let fresh = build_install_plan(&opts, None);
        assert_eq!(fresh.mode, InstallMode::Install);
        assert_eq!(fresh.steps.len(), 6);
        assert!(!fresh.steps[2].enabled); // PATH disabled
        assert!(fresh.steps[3].enabled); // Shortcuts enabled
        assert!(!fresh.steps[4].enabled); // HID driver opt-in disabled by default

        let existing = ExistingInstall {
            install_dir: opts.install_dir.clone(),
            version: "0.1.0".to_string(),
            installed_files: vec![PRIMARY_BINARY.to_string()],
            installed_hid_driver: false,
        };
        let repair = build_install_plan(&opts, Some(&existing));
        assert_eq!(repair.mode, InstallMode::Repair);
    }

    #[test]
    fn wizard_state_transitions_install_flow() {
        let mut state = WizardState::new(false, false);
        assert_eq!(state.step, WizardStep::Welcome);
        assert_eq!(state.mode, InstallMode::Install);

        assert_eq!(state.advance().unwrap(), WizardStep::Options);
        assert_eq!(state.back().unwrap(), WizardStep::Welcome);
        assert_eq!(state.advance().unwrap(), WizardStep::Options);
        assert_eq!(state.advance().unwrap(), WizardStep::Installing);
        assert!(state.back().is_err());
        assert_eq!(state.advance().unwrap(), WizardStep::Complete);
        assert!(state.advance().is_err());
    }

    #[test]
    fn wizard_state_transitions_uninstall_flow() {
        let mut state = WizardState::new(true, false);
        assert_eq!(state.mode, InstallMode::Repair);
        assert_eq!(
            state.enter_uninstall().unwrap(),
            WizardStep::UninstallConfirm
        );
        assert_eq!(state.mode, InstallMode::Uninstall);
        assert_eq!(state.back().unwrap(), WizardStep::Welcome);
        assert_eq!(state.mode, InstallMode::Repair);

        assert_eq!(
            state.enter_uninstall().unwrap(),
            WizardStep::UninstallConfirm
        );
        assert_eq!(state.advance().unwrap(), WizardStep::Uninstalling);
        assert_eq!(state.advance().unwrap(), WizardStep::Uninstalled);
        assert!(state.advance().is_err());
    }

    #[test]
    fn wizard_state_starts_on_uninstall_when_flag_passed() {
        let state = WizardState::new(true, true);
        assert_eq!(state.step, WizardStep::UninstallConfirm);
        assert_eq!(state.mode, InstallMode::Uninstall);
    }

    #[test]
    fn uninstall_plan_contains_all_six_steps() {
        let plan = build_uninstall_plan(Path::new(r"C:\Temp\RHM"));
        assert_eq!(plan.steps.len(), 6);
        assert!(plan.steps.iter().all(|s| s.enabled));
    }
}
