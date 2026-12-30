#!/usr/bin/env bash
set -euo pipefail

# Remote Harness MCP — Optional macOS Virtual HID (DriverKit) Setup Helper
# Supports Intel (x86_64) and Apple Silicon (arm64) via the Apple-signed &
# notarized Karabiner-DriverKit-VirtualHIDDevice fast-track driver.
# Opt-in only; never executed automatically without explicit user consent.

KARABINER_MANAGER_APP="/Applications/.Karabiner-VirtualHIDDevice-Manager.app"
KARABINER_MANAGER_BIN="${KARABINER_MANAGER_APP}/Contents/MacOS/Karabiner-VirtualHIDDevice-Manager"
KARABINER_SUPPORT_DIR="/Library/Application Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice"
KARABINER_DAEMON_PLIST="/Library/LaunchDaemons/org.pqrs.Karabiner-DriverKit-VirtualHIDDeviceDaemon.plist"
RHM_SOCKET_PATH="${RHM_MACOS_HID_SOCKET:-/var/run/rhm-input-broker.sock}"

ACTION=""

usage() {
  cat <<'EOF'
Usage: install-macos-hid.sh [--install | --uninstall | --status]

Options:
  --install     Install / activate Karabiner-DriverKit-VirtualHIDDevice (Universal2:
                Intel x86_64 + Apple Silicon arm64) and verify DriverKit approval.
  --uninstall   Deactivate the DriverKit virtual HID extension and stop the daemon.
  --status      Check Karabiner VirtualHIDDevice installation, system extension, and
                RHM HID broker socket status.
  -h, --help    Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install)   ACTION="install"; shift ;;
    --uninstall) ACTION="uninstall"; shift ;;
    --status)    ACTION="status"; shift ;;
    -h|--help)   usage; exit 0 ;;
    *)           echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$ACTION" ]]; then
  ACTION="status"
fi

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "ERROR: install-macos-hid.sh is only supported on macOS (Darwin)." >&2
  exit 1
fi

do_status() {
  echo "Remote Harness MCP — macOS Virtual HID (DriverKit) Status"
  echo "Architecture: $(uname -m)"
  if [[ -d "$KARABINER_MANAGER_APP" || -d "$KARABINER_SUPPORT_DIR" ]]; then
    echo "Karabiner VirtualHIDDevice: INSTALLED"
  else
    echo "Karabiner VirtualHIDDevice: NOT INSTALLED"
  fi
  if command -v systemextensionsctl >/dev/null 2>&1; then
    echo "System Extensions (VirtualHIDDevice):"
    systemextensionsctl list 2>/dev/null | grep -iE "VirtualHIDDevice|pqrs|rhm-vhid" || echo "  (none active)"
  fi
  if [[ -S "$RHM_SOCKET_PATH" ]]; then
    echo "HID Broker Socket: READY ($RHM_SOCKET_PATH)"
  else
    echo "HID Broker Socket: NOT FOUND ($RHM_SOCKET_PATH)"
  fi
}

do_install() {
  echo "Installing optional macOS Virtual HID Driver (Karabiner-DriverKit-VirtualHIDDevice)..."

  if [[ ! -d "$KARABINER_MANAGER_APP" && ! -d "$KARABINER_SUPPORT_DIR" ]]; then
    if command -v brew >/dev/null 2>&1; then
      echo "Installing Karabiner-Elements / VirtualHIDDevice via Homebrew cask..."
      brew install --cask karabiner-elements || {
        echo "WARN: Homebrew installation failed. Install Karabiner-DriverKit-VirtualHIDDevice manually from:" >&2
        echo "  https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/releases" >&2
        exit 1
      }
    else
      echo "Homebrew not found."
      echo "Please download and install the Apple-signed Universal2 .pkg from:"
      echo "  https://github.com/pqrs-org/Karabiner-DriverKit-VirtualHIDDevice/releases"
      echo "Then re-run: $0 --install"
      exit 1
    fi
  fi

  if [[ -x "$KARABINER_MANAGER_BIN" ]]; then
    echo "Activating DriverKit VirtualHIDDevice system extension..."
    "$KARABINER_MANAGER_BIN" activate || true
    echo ""
    echo "NOTE: If macOS prompts to allow the DriverKit extension, open:"
    echo "  System Settings -> Privacy & Security -> Driver Extensions (or General -> Login Items & Extensions)"
    echo "and approve Karabiner-DriverKit-VirtualHIDDevice."
  fi

  if [[ -f "$KARABINER_DAEMON_PLIST" ]]; then
    echo "Ensuring VirtualHIDDevice daemon is loaded (may prompt for sudo)..."
    sudo launchctl bootstrap system "$KARABINER_DAEMON_PLIST" 2>/dev/null || \
      sudo launchctl kickstart -k system/org.pqrs.Karabiner-DriverKit-VirtualHIDDeviceDaemon 2>/dev/null || true
  fi

  echo "[ OK ] macOS virtual HID setup step completed."
  do_status
}

do_uninstall() {
  echo "Deactivating optional macOS Virtual HID Driver..."
  if [[ -x "$KARABINER_MANAGER_BIN" ]]; then
    "$KARABINER_MANAGER_BIN" deactivate || true
  fi
  if [[ -f "$KARABINER_DAEMON_PLIST" ]]; then
    sudo launchctl bootout system "$KARABINER_DAEMON_PLIST" 2>/dev/null || true
  fi
  echo "[ OK ] macOS virtual HID driver deactivated."
}

case "$ACTION" in
  status)
    do_status
    ;;
  install)
    do_install
    ;;
  uninstall)
    do_uninstall
    ;;
esac
