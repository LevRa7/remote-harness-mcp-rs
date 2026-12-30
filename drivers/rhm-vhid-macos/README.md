# `rhm-vhid-macos` — macOS Universal2 `HIDDriverKit` (`.dext`) Blueprint (Phase B)

Phase A (active today) uses the Apple-signed & notarized `Karabiner-DriverKit-VirtualHIDDevice` via `scripts/install-macos-hid.sh` and `crates/rhm-core/src/hid_macos.rs` (works on stock Intel `x86_64` and Apple Silicon `arm64` without disabling SIP).

This directory documents the Phase B custom Universal2 `HIDDriverKit` system extension (`io.github.LevRa7.rhm.vhid.dext`) for full independence from third-party DriverKit packages once Apple DriverKit entitlements are approved.

## Target Architecture
- **Extension class:** `IOUserHIDDevice` (C++ DriverKit SDK) embedded inside `RemoteHarnessMCP.app/Contents/Library/SystemExtensions/io.github.LevRa7.rhm.vhid.dext`.
- **Architectures:** Universal2 (`x86_64` + `arm64`).
- **HID Report Descriptor:** identical composite descriptor to `drivers/rhm-vhid/rhm_vhid.h`:
  - **Report ID 1 (8 bytes):** Absolute Mouse (`Buttons` 1–3, `X/Y` `0..32767`, `WheelV`, `WheelH`).
  - **Report ID 2 (9 bytes):** 6KRO Boot Keyboard (`Modifiers` `0xE0..0xE7` + 6 USB HID Usage Page `0x07` keys).
- **Host IPC:** `IOUserClient` subclass (`RhmVhidUserClient`) accepting raw report buffers via `IOConnectCallStructMethod`, restricted to clients signed with the same Apple Team ID (`com.apple.developer.driverkit.userclient-access`).
- **Lifecycle:** Activated on opt-in via `OSSystemExtensionManager.shared.submitRequest(.activationRequest(...))`; user approves once in *System Settings → Privacy & Security → Driver Extensions*.

## Required Apple Entitlements
Request these entitlements in the Apple Developer Portal for the Team ID:
1. `com.apple.developer.driverkit`
2. `com.apple.developer.driverkit.family.hid.device`
3. `com.apple.developer.driverkit.userclient-access` (on the host `RemoteHarnessMCP.app` / broker)

## Signing & Notarization
Build and sign with a stable Developer ID so macOS TCC permissions persist across updates:
```bash
RHM_CODESIGN_IDENTITY="Developer ID Application: <Your Name> (<TEAMID>)" \
RHM_NOTARY_PROFILE="rhm-notary" \
./scripts/build-macos-dmg.sh --x64-dir target/x86_64-apple-darwin/release --arm64-dir target/aarch64-apple-darwin/release
```
