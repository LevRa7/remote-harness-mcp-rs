# Optional Virtual HID Peripheral Driver — Cross-Platform Architecture & Plan

## 1. Goals & Scope

Add an **opt-in virtual peripheral (HID) input layer** to `remote-harness-mcp-rs` so that when the user explicitly installs and enables the driver, `desktop_input` (and `gui_agent` / `plan_runner`) can dispatch mouse and keyboard events through a real OS HID device instead of synthetic user-space APIs (`SendInput` / `CGEventPost` / `XTEST`).

### Key Requirements
- **Opt-in at install time:** disabled by default; user explicitly checks the option in the installer (or passes a CLI flag).
- **Opt-in at runtime:** driver presence alone does **not** automatically enable elevated/admin window input; controlled via `NodePolicy` and local desktop UI settings.
- **Zero regression fallback:** if the driver is not installed, disabled, or the broker service is unavailable, `desktop_input` transparently falls back to the existing OS API backend (`SendInput` / `CGEvent` / `X11 XTEST`) unless strict `HidDriverOnly` mode is configured.
- **Cross-platform parity:** unified `InputBackend` abstraction in `rhm-core` supporting:
  - **Windows (x64, arm64, x86)** — primary implementation target (Phase 9.1–9.4)
  - **macOS (Universal: x86_64 + Apple Silicon arm64)** — DriverKit / Karabiner VirtualHIDDevice (Phase 9.5)
  - **Linux (x64, arm64)** — built-in kernel `/dev/uinput` + `udev` rule (Phase 9.6)
  - **Hardware USB-HID fallback (optional future)** — RP2040/ESP32-S3 serial-to-HID bridge (zero OS driver signing required).

---

## 2. Platform Matrix & OS Constraints

| Layer | Windows (x64 / arm64) | macOS (x86_64 / arm64) | Linux (x64 / arm64) |
| :--- | :--- | :--- | :--- |
| **Default backend (fallback)** | `Win32SendInputBackend` (`SendInput`) | `MacOsCGEventBackend` (`CGEventPost`) | `LinuxX11Backend` (`x11rb` XTEST) |
| **HID backend (opt-in)** | `WinHidBrokerBackend` | `MacOsHidDriverBackend` | `LinuxUinputBackend` |
| **Driver / Kernel interface** | `drivers/rhm-vhid` (UMDF2 + Microsoft VHF) | `Karabiner-DriverKit-VirtualHIDDevice` (fast track) or `drivers/rhm-vhid-macos` (`.dext` `HIDDriverKit`) | Built-in `/dev/uinput` |
| **Privileged broker / IPC** | `crates/rhm-input-broker` (Windows Service, `LocalSystem`, Named Pipe `\\.\pipe\rhm-input-broker`) | Unix socket to Karabiner Daemon or `IOUserClient` to `.dext` | Direct `/dev/uinput` fd via `rhm-input` group (`0660`) |
| **Installer opt-in** | Checkbox in `rhm-installer` + elevated `pnputil` & SCM registration | Checkbox in `Install Remote Harness MCP.app` + `OSSystemExtensionManager` / `.pkg` | Flag / prompt in `.deb` postinst & `install.sh` (`udev` rule) |
| **Signing requirements** | Dev: `testsigning on`; Prod: EV cert + Microsoft Partner Center Attestation Signing (WHQL) | Fast track: Karabiner already Apple-signed & notarized; Custom `.dext`: Apple Developer ID + DriverKit Entitlements | None (kernel built-in) |

### Important OS Realities
1. **Windows UAC / Secure Desktop:**
   - A VHF HID driver bypasses UIPI for elevated admin windows and can inject input on the Secure Desktop (`Winlogon`), **but** user-session `screen_capture` (GDI/DXGI) cannot capture `Winlogon` (returns a black frame). Seeing UAC prompts requires either capturing via a privileged `LocalSystem` helper or keeping UAC on the non-secure desktop.
2. **macOS Apple Silicon (ARM64) & TCC:**
   - Legacy `.kext` drivers are effectively unusable on stock Apple Silicon; only `DriverKit` (`.dext`) works without disabling SIP / Reduced Security.
   - `scripts/build-macos-dmg.sh` currently uses ad-hoc signing (`codesign --sign -`), which invalidates TCC grants on every rebuild; migrating to a stable signing identity prevents recurring Accessibility/Screen Recording prompts.
   - Touch ID prompts cannot be automated; password fallback requires explicit user policy.
3. **Anti-bot / CAPTCHA systems:**
   - A virtual HID driver only removes OS-level synthetic input flags (`LLMHF_INJECTED` / `CGEvent` synthetic markers). Browser/TLS fingerprints, WebDriver/CDP signals, and IP reputation are independent layers.

---

## 3. Core Architecture

```text
MCP Client / Model
   │  desktop_input(...) / mesh_status()
   ▼
crates/rhm-core
   ├── policy.rs          (InputBackendPreference, allow_elevated_input)
   ├── gui_safety.rs      (UIPI policy gate, desktop lease, Esc/physical kill-switch, audit log)
   └── desktop_input.rs   (InputBackend trait + BackendStatus + dispatch)
         │
         ├──► OsApiBackend (Win32 SendInput / macOS CGEvent / Linux XTEST)
         └──► HidDriverBackend
                │
                ├── [Windows] Named Pipe (\\.\pipe\rhm-input-broker) -> rhm-input-broker (Service) -> rhm-vhid (UMDF2 VHF)
                ├── [macOS]   Unix Socket / IOUserClient             -> Karabiner Daemon / rhm-vhid.dext
                └── [Linux]   /dev/uinput (evdev ABS/REL + KEY)
```

### 3.1 `crates/rhm-core` Design
- **`policy.rs`:**
  - `pub enum InputBackendPreference { Auto, OsApiOnly, HidDriverOnly }` (default: `Auto`, with `RHM_INPUT_BACKEND` env override).
  - `pub allow_elevated_input: bool` (default: `false`, with `RHM_ALLOW_ELEVATED_INPUT` env override).
- **`desktop_input.rs`:**
  - `pub struct HidDriverStatus { installed: bool, broker_reachable: bool, active_backend: &'static str, elevated_input_allowed: bool, driver_version: Option<String>, detail: Option<String> }`
  - `pub fn input_backend_status(policy: &NodePolicy) -> HidDriverStatus` — exposed in `mesh_status` and `desktop_input` responses (`backend` field) so the model knows whether HID is active.
  - `trait InputBackend` for mouse/keyboard operations (`move_pointer`, `click`, `drag`, `scroll`, `type_text`, `key_press`, `release_all`).
  - `WinHidBrokerClient`: lightweight synchronous Named Pipe client with short connect/IO timeout, falling back to `Win32SendInputBackend` in `Auto` mode when the broker is absent.
- **`gui_safety.rs`:**
  - When `active_backend == "hid_driver"` and `policy.allow_elevated_input == true`, elevated windows are allowed and recorded via structured audit logging (`tracing::warn!` + ring buffer) instead of returning `ELEVATED_WINDOW_BLOCKED`.
  - When `policy.allow_elevated_input == false`, `ELEVATED_WINDOW_BLOCKED` remains enforced even if the HID driver is installed.
  - Physical kill-switch (`Esc` / lease revocation) calls `release_all()` on the active backend.

### 3.2 `crates/rhm-input-broker` (Windows Service)
- Runs as `LocalSystem` (service name: `RhmInputBroker`).
- Opens exclusive handle to `rhm-vhid` device interface (protected by SDDL: `D:P(A;;GA;;;SY)(A;;GA;;;BA)`).
- Exposes Named Pipe `\\.\pipe\rhm-input-broker` with restricted DACL (active interactive user / Administrators only, rejecting Low/AppContainer integrity clients).
- JSON-lines / compact framing protocol:
  - `{"op":"ping"}` → `{"ok":true,"driver_ready":true,"version":"0.4.1","mode":"vhid|mock"}`
  - `{"op":"move_abs","x":...,"y":...}` (normalized `0..32767` virtual desktop coordinates)
  - `{"op":"mouse_btn","button":"left|right|middle","down":true|false}`
  - `{"op":"wheel","delta_y":...,"delta_x":...}`
  - `{"op":"key","usage":...,"down":true|false}` (HID Usage Page `0x07`)
  - `{"op":"release_all"}`
- **Fail-safe watchdog:** automatically submits `release_all` whenever a client disconnects or after an idle hold timeout (e.g., 5s).
- Supports `--mock` / `--console` mode for deterministic local and CI integration testing without a loaded kernel driver.

### 3.3 `drivers/rhm-vhid` (Windows UMDF2 + VHF Driver)
- Built with Windows Driver Kit (WDK) for `x64` and `arm64`.
- Registers a composite HID device via `VhfCreate`:
  - Report ID 1: Absolute Mouse (`X: 0..32767`, `Y: 0..32767`, Buttons 1–3, Wheel, AC Pan).
  - Report ID 2: Standard 6-key rollover Boot Keyboard (Modifier byte + 6 HID Usage IDs).
- Accepts custom IOCTL (`IOCTL_RHM_VHID_SUBMIT_REPORT`) from `rhm-input-broker` and forwards directly to `VhfReadReportSubmit`.

### 3.4 `crates/rhm-installer` & Packaging
- **`config.rs`:**
  - Add `pub install_hid_driver: bool` (default `false`) to `InstallOptions` and `InstallManifest`.
  - Add `install_driver` step to `build_install_plan` and `uninstall_driver` step to `build_uninstall_plan`.
- **`cli.rs`:**
  - Add `--install-hid-driver` and `--elevated-driver-op <install|uninstall>` internal submode.
- **`gui.rs` & `assets/index.html`:**
  - Add opt-in checkbox on Step 2 (`Options`) with clear UAC & security notice (RU/EN localized).
- **`engine.rs` & `win_sys.rs`:**
  - Extend `SystemHooks` with `install_hid_driver(&self, install_dir: &Path)`, `uninstall_hid_driver(&self, install_dir: &Path)`, and `is_hid_driver_installed(&self) -> bool`.
  - Because `rhm-installer` runs per-user without UAC by default, when `install_hid_driver` is checked, `win_sys.rs` invokes an elevated helper (`ShellExecuteW("runas", ...)`) that runs `pnputil /add-driver ... /install` and registers/starts `RhmInputBroker`.
  - Uninstall cleans up both the service and the driver store entry (`pnputil /delete-driver ... /uninstall`).
- **`scripts/build-win-installer.ps1`:**
  - Bundle `rhm-input-broker.exe` and optional `driver/` payload (`rhm-vhid.inf`, `rhm-vhid.dll`, `rhm-vhid.cat`) into `rhm-payload-<ArchLabel>.zip`.

### 3.5 `crates/rhm-desktop` Controls
- Display HID driver status (`Not installed` / `Active` / `Service stopped`).
- Local-only toggle for **Allow Elevated Window Input** (cannot be enabled remotely when `remote_control` is locked).
- Button to install/remove the HID driver post-install (launches `rhm-installer` elevated driver operation).
- Visual indicator when HID input is active.

---

## 4. Security & Safety Model

1. **Two-step opt-in:** unchecked by default in installer + `allow_elevated_input = false` by default in `NodePolicy`.
2. **LPE prevention:** strict SDDL on both the VHF device node (`SYSTEM` / `Administrators` only) and the Named Pipe (integrity + session check).
3. **Fail-safe state reset:** `release_all` on client disconnect, lease expiry, or `Esc` kill-switch.
4. **Audit trail:** every HID action targeting an elevated window is logged with timestamp, target PID, and window title.

---

## 5. Phased Implementation Plan

### Phase 9.1 — Core Abstraction & Policy (`rhm-core`) [Windows First]
- [ ] Add `InputBackendPreference` (`Auto`, `OsApiOnly`, `HidDriverOnly`) and `allow_elevated_input` to `NodePolicy` (`crates/rhm-core/src/policy.rs`).
- [ ] Define `HidDriverStatus`, `HidBrokerProtocol`, and `InputBackend` dispatch in `crates/rhm-core/src/desktop_input.rs` (keeping `Win32SendInputBackend` as default/fallback).
- [ ] Implement Windows Named Pipe client (`WinHidBrokerBackend`) in `desktop_input.rs` with `VkKeyScanExW` → HID Usage mapping and automatic fallback.
- [ ] Update `gui_safety.rs` UIPI gate (`enforce_uipi`) to honor `allow_elevated_input` when HID backend is active, plus audit logging.
- [ ] Surface `input_backend` / `hid_driver` status in `mesh_status` (`node_tools.rs`) and `desktop_input` results.
- [ ] Add unit tests for policy gating, fallback behavior, HID usage mapping, and mock IPC.

### Phase 9.2 — Windows Input Broker Service (`crates/rhm-input-broker`)
- [ ] Create `crates/rhm-input-broker` in workspace (`Cargo.toml`).
- [ ] Implement Named Pipe server with SDDL ACL, client integrity check, and disconnect `release_all` watchdog.
- [ ] Implement Windows Service Control Manager (SCM) lifecycle (`--service`) plus `--console --mock` mode for E2E testing.
- [ ] Implement `VhfDevice` IOCTL bridge ready to connect to `rhm-vhid`.

### Phase 9.3 — Windows Installer & Packaging (`crates/rhm-installer`, `scripts/build-win-installer.ps1`)
- [ ] Add `install_hid_driver: bool` to `InstallOptions`, `InstallManifest`, `Cli`, `InitPayload`, and `IpcCommand::StartInstall`.
- [ ] Add RU/EN opt-in checkbox with UAC notice to `crates/rhm-installer/assets/index.html`.
- [ ] Extend `SystemHooks` (`engine.rs`) and `RealSystemHooks` (`win_sys.rs`) with elevated `install_hid_driver` / `uninstall_hid_driver` (`pnputil` + service SCM).
- [ ] Update `scripts/build-win-installer.ps1` to stage `rhm-input-broker.exe` and optional `driver/` bundle.
- [ ] Add installer unit tests with `NoopSystemHooks`.

### Phase 9.4 — Windows UMDF2 VHF Driver (`drivers/rhm-vhid`) & `rhm-desktop` UI
- [ ] Implement UMDF2 + VHF virtual composite HID driver (absolute mouse + boot keyboard) in `drivers/rhm-vhid/`.
- [ ] Add WDK build & test-signing script (`scripts/build-win-vhid.ps1`) + documentation for WHQL Attestation Signing.
- [ ] Add HID driver status card, install/uninstall button, and local-only `allow_elevated_input` toggle in `crates/rhm-desktop`.

### Phase 9.5 — macOS (Intel x86_64 + Apple Silicon ARM64)
- [ ] Add `MacOsHidDriverBackend` in `crates/rhm-core/src/desktop_input.rs` (Phase A: `Karabiner-DriverKit-VirtualHIDDevice` Unix socket client with closed-loop `CGEventGetLocation` cursor correction).
- [ ] Add opt-in HID driver install step to `scripts/build-macos-dmg.sh` (`Install Remote Harness MCP.app`) and `rhm-desktop`.
- [ ] Replace ad-hoc `codesign --sign -` with configurable Developer ID signing & notarization in `scripts/build-macos-dmg.sh` so TCC permissions persist across updates.
- [ ] (Phase B, optional) Implement custom Universal2 `drivers/rhm-vhid-macos/` (`HIDDriverKit` `.dext`) with absolute mouse descriptor once Apple DriverKit entitlements are approved.

### Phase 9.6 — Linux (`x64` / `arm64`)
- [ ] Implement `LinuxUinputBackend` (`/dev/uinput` `EV_ABS` + `EV_KEY` virtual device) in `crates/rhm-core/src/desktop_input.rs`.
- [ ] Add optional `udev` rule (`99-rhm-uinput.rules`, group `rhm-input`) to `scripts/build-deb.sh` and `install.sh`.
