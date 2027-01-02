#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

BINARY=""
DESKTOP_BINARY=""
ARCH=""
VERSION=""
OUT_DIR="dist"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BINARY="$2"; shift 2 ;;
    --desktop-binary) DESKTOP_BINARY="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$BINARY" || ! -f "$BINARY" ]]; then
  echo "ERROR: --binary path is required and must exist" >&2
  exit 1
fi

if [[ -z "$ARCH" ]]; then
  case "$(uname -m)" in
    x86_64|amd64) ARCH="amd64" ;;
    aarch64|arm64) ARCH="arm64" ;;
    *) echo "ERROR: unsupported arch $(uname -m); pass --arch" >&2; exit 1 ;;
  esac
fi

if [[ -z "$VERSION" ]]; then
  if [[ -n "${GITHUB_REF_NAME:-}" && "${GITHUB_REF_NAME}" == v* ]]; then
    VERSION="${GITHUB_REF_NAME#v}"
  else
    VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n1)"
  fi
fi
VERSION="${VERSION#v}"
if [[ -z "$VERSION" ]]; then
  VERSION="0.1.0"
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

PKG_ROOT="$STAGE/rhm-node_${VERSION}_${ARCH}"
mkdir -p \
  "$PKG_ROOT/DEBIAN" \
  "$PKG_ROOT/usr/bin" \
  "$PKG_ROOT/usr/lib/systemd/user" \
  "$PKG_ROOT/usr/share/doc/rhm-node" \
  "$PKG_ROOT/usr/share/remote-harness-mcp/hid"

# Bundle optional Linux /dev/uinput HID assets (opt-in only; not auto-enabled)
if [[ -f "$REPO_ROOT/packaging/linux/99-rhm-uinput.rules" ]]; then
  install -m 0644 "$REPO_ROOT/packaging/linux/99-rhm-uinput.rules" \
    "$PKG_ROOT/usr/share/remote-harness-mcp/hid/99-rhm-uinput.rules"
fi
if [[ -f "$REPO_ROOT/packaging/linux/rhm-uinput.conf" ]]; then
  install -m 0644 "$REPO_ROOT/packaging/linux/rhm-uinput.conf" \
    "$PKG_ROOT/usr/share/remote-harness-mcp/hid/rhm-uinput.conf"
fi
if [[ -f "$REPO_ROOT/scripts/install-linux-hid.sh" ]]; then
  install -m 0755 "$REPO_ROOT/scripts/install-linux-hid.sh" \
    "$PKG_ROOT/usr/share/remote-harness-mcp/hid/install-linux-hid.sh"
fi

HAS_DESKTOP=0
if [[ -n "$DESKTOP_BINARY" && -f "$DESKTOP_BINARY" ]]; then
  HAS_DESKTOP=1
  # Multi-call binary: install rhm-desktop once and symlink rhm-node / rhm to it
  install -m 0755 "$DESKTOP_BINARY" "$PKG_ROOT/usr/bin/rhm-desktop"
  ln -sfn rhm-desktop "$PKG_ROOT/usr/bin/rhm-node"
  ln -sfn rhm-desktop "$PKG_ROOT/usr/bin/rhm"

  ICON_512="$REPO_ROOT/assets/icons/rhm-icon-512.png"
  ICON_256="$REPO_ROOT/assets/icons/rhm-icon-256.png"
  if [[ -f "$ICON_256" ]]; then
    mkdir -p "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps"
    install -m 0644 "$ICON_256" "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps/rhm-desktop.png"
  elif [[ -f "$ICON_512" ]]; then
    mkdir -p "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps"
    install -m 0644 "$ICON_512" "$PKG_ROOT/usr/share/icons/hicolor/256x256/apps/rhm-desktop.png"
  fi
  if [[ -f "$ICON_512" ]]; then
    mkdir -p "$PKG_ROOT/usr/share/icons/hicolor/512x512/apps"
    install -m 0644 "$ICON_512" "$PKG_ROOT/usr/share/icons/hicolor/512x512/apps/rhm-desktop.png"
  fi

  mkdir -p "$PKG_ROOT/usr/share/applications"
  cat > "$PKG_ROOT/usr/share/applications/rhm-desktop.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Remote Harness MCP
Comment=Local MCP node & AI agent orchestrator
Exec=/usr/bin/rhm-desktop
Icon=rhm-desktop
Terminal=false
Categories=Development;Utility;Network;
StartupWMClass=rhm-desktop
DESKTOP
  chmod 0644 "$PKG_ROOT/usr/share/applications/rhm-desktop.desktop"
elif [[ -n "$DESKTOP_BINARY" ]]; then
  echo "WARNING: --desktop-binary '$DESKTOP_BINARY' not found; falling back to headless rhm-node" >&2
  install -m 0755 "$BINARY" "$PKG_ROOT/usr/bin/rhm-node"
  ln -sfn rhm-node "$PKG_ROOT/usr/bin/rhm"
else
  install -m 0755 "$BINARY" "$PKG_ROOT/usr/bin/rhm-node"
  ln -sfn rhm-node "$PKG_ROOT/usr/bin/rhm"
fi

cat > "$PKG_ROOT/usr/lib/systemd/user/rhm-node.service" <<'UNIT'
[Unit]
Description=Remote Harness MCP Node
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
EnvironmentFile=-%h/.config/remote-harness-mcp/env
ExecStart=/usr/bin/rhm-node --funnel
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
UNIT
chmod 0644 "$PKG_ROOT/usr/lib/systemd/user/rhm-node.service"

cat > "$PKG_ROOT/usr/share/doc/rhm-node/copyright" <<'COPY'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: remote-harness-mcp-rs
Source: https://github.com/LevRa7/remote-harness-mcp-rs

Files: *
Copyright: LevRa7
License: MIT
COPY
chmod 0644 "$PKG_ROOT/usr/share/doc/rhm-node/copyright"

INSTALLED_SIZE="$(du -sk "$PKG_ROOT/usr" | awk '{print $1}')"

{
  cat <<CTRL
Package: rhm-node
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: LevRa7 <https://github.com/LevRa7/remote-harness-mcp-rs>
Homepage: https://github.com/LevRa7/remote-harness-mcp-rs
Depends: libc6, ca-certificates
CTRL
  if [[ "$HAS_DESKTOP" -eq 1 ]]; then
    echo "Recommends: libwebkit2gtk-4.1-0, libgtk-3-0t64 | libgtk-3-0, libayatana-appindicator3-1, xdg-utils"
  fi
  cat <<'CTRL'
Description: Remote Harness MCP standalone node and CLI
 Standalone Model Context Protocol (MCP) server node written in Rust with
 embedded Tailscale Funnel and Cloudflare Quick Tunnel support, filesystem
 and shell tools, public file sharing, and Google Drive transfer.
CTRL
} > "$PKG_ROOT/DEBIAN/control"
chmod 0644 "$PKG_ROOT/DEBIAN/control"

cat > "$PKG_ROOT/DEBIAN/postinst" <<'POSTINST'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "configure" ]]; then
  if [[ "${RHM_INSTALL_HID_DRIVER:-0}" == "1" ]] && [[ -x /usr/share/remote-harness-mcp/hid/install-linux-hid.sh ]]; then
    /usr/share/remote-harness-mcp/hid/install-linux-hid.sh --install
  else
    echo "Optional virtual HID input (/dev/uinput) is disabled by default."
    echo "To enable it later, run: sudo /usr/share/remote-harness-mcp/hid/install-linux-hid.sh --install"
  fi
fi
POSTINST
chmod 0755 "$PKG_ROOT/DEBIAN/postinst"

mkdir -p "$OUT_DIR"
DEB_PATH="${OUT_DIR}/rhm-node_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$PKG_ROOT" "$DEB_PATH"

echo "Built $DEB_PATH"
dpkg-deb --info "$DEB_PATH"
dpkg-deb --contents "$DEB_PATH"