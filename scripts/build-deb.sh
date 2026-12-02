#!/usr/bin/env bash
set -euo pipefail

BINARY=""
ARCH=""
VERSION=""
OUT_DIR="dist"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BINARY="$2"; shift 2 ;;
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
  "$PKG_ROOT/usr/share/doc/rhm-node"

install -m 0755 "$BINARY" "$PKG_ROOT/usr/bin/rhm-node"
ln -s rhm-node "$PKG_ROOT/usr/bin/rhm"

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

cat > "$PKG_ROOT/DEBIAN/control" <<CTRL
Package: rhm-node
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: LevRa7 <https://github.com/LevRa7/remote-harness-mcp-rs>
Homepage: https://github.com/LevRa7/remote-harness-mcp-rs
Depends: libc6, ca-certificates
Description: Remote Harness MCP standalone node and CLI
 Standalone Model Context Protocol (MCP) server node written in Rust with
 embedded Tailscale Funnel and Cloudflare Quick Tunnel support, filesystem
 and shell tools, public file sharing, and Google Drive transfer.
CTRL
chmod 0644 "$PKG_ROOT/DEBIAN/control"

mkdir -p "$OUT_DIR"
DEB_PATH="${OUT_DIR}/rhm-node_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$PKG_ROOT" "$DEB_PATH"

echo "Built $DEB_PATH"
dpkg-deb --info "$DEB_PATH"
dpkg-deb --contents "$DEB_PATH"