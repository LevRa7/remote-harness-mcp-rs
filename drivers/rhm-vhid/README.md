# `rhm-vhid` — Windows UMDF2 + Virtual HID Framework (VHF) Driver

Optional virtual composite HID peripheral driver (Absolute Mouse + Boot Keyboard) for `remote-harness-mcp-rs`.

## Architecture
- **Driver model:** UMDF2 (`WUDFRd`) + Microsoft Virtual HID Framework (`vhf.sys` lower filter).
- **Device interface:** `\DosDevices\RhmVhid` (`\\.\RhmVhid`), locked via INF SDDL `D:P(A;;GA;;;SY)(A;;GA;;;BA)` so only `LocalSystem` (`rhm-input-broker`) and Administrators can submit HID reports.
- **IOCTL contract:** `IOCTL_RHM_VHID_SUBMIT_REPORT` (`0x00228004`) accepts either:
  - 8-byte `RHM_VHID_MOUSE_REPORT` (Report ID `1`, `X/Y` in `0..32767`, buttons, vertical/horizontal wheel)
  - 9-byte `RHM_VHID_KEYBOARD_REPORT` (Report ID `2`, modifier bitmask + 6 HID Usage Page `0x07` keys)

## Prerequisites (Windows Build Host)
1. Visual Studio 2022 with **Desktop development with C++** + Spectre-mitigated libraries.
2. **Windows Driver Kit (WDK) 10/11** matching the installed Windows SDK.

## Local Build & Test Signing (Dev / VM)
```powershell
# 1. Enable test-signed drivers on a dev VM (requires Secure Boot off + reboot):
bcdedit /set testsigning on

# 2. Build, generate catalog (.cat), and test-sign for x64 (or arm64):
.\scripts\build-win-vhid.ps1 -Arch x64 -TestSign

# 3. Install virtual root-enumerated device & driver:
pnputil /add-driver drivers\rhm-vhid\dist\x64\rhm-vhid.inf /install
devcon install drivers\rhm-vhid\dist\x64\rhm-vhid.inf Root\RhmVhid
```

Once `drivers\rhm-vhid\dist\<Arch>\` is populated, `scripts\build-win-installer.ps1` automatically bundles `driver/` alongside `rhm-input-broker.exe` inside the installer payload.

## Production Release Signing (WHQL / Attestation)
For Windows 10/11 hosts with Secure Boot enabled:
1. Sign the driver submission CAB with an **EV Code Signing Certificate**.
2. Submit the package to **Microsoft Partner Center (Hardware Dev Center)** for **Attestation Signing** (or HLK WHQL).
3. Download the Microsoft-signed `rhm-vhid.cat` / `rhm-vhid.dll` / `rhm-vhid.inf` into `drivers/rhm-vhid/dist/<Arch>/` before running `scripts/build-win-installer.ps1`.
