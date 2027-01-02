#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

X64_DIR=""
ARM64_DIR=""
BIN_DIR=""
ARCH=""
VERSION=""
OUT_DIR="dist"
CODESIGN_IDENTITY="${RHM_CODESIGN_IDENTITY:--}"
NOTARY_PROFILE="${RHM_NOTARY_PROFILE:-}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --x64-dir) X64_DIR="$2"; shift 2 ;;
    --arm64-dir) ARM64_DIR="$2"; shift 2 ;;
    --bin-dir) BIN_DIR="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --codesign-identity) CODESIGN_IDENTITY="$2"; shift 2 ;;
    --notary-profile) NOTARY_PROFILE="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$VERSION" ]]; then
  if [[ -n "${GITHUB_REF_NAME:-}" && "${GITHUB_REF_NAME}" == v* ]]; then
    VERSION="${GITHUB_REF_NAME#v}"
  else
    VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
  fi
fi
VERSION="${VERSION#v}"
[[ -n "$VERSION" ]] || VERSION="0.2.3"

if [[ -z "$X64_DIR" && -z "$ARM64_DIR" && -z "$BIN_DIR" ]]; then
  BIN_DIR="$REPO_ROOT/target/release"
fi

if [[ -n "$X64_DIR" && -n "$ARM64_DIR" ]]; then
  DMG_LABEL="Universal"
elif [[ -n "$X64_DIR" ]]; then
  DMG_LABEL="x86_64"
elif [[ -n "$ARM64_DIR" ]]; then
  DMG_LABEL="aarch64"
else
  case "${ARCH:-$(uname -m)}" in
    x86_64|amd64) DMG_LABEL="x86_64" ;;
    aarch64|arm64) DMG_LABEL="aarch64" ;;
    *) DMG_LABEL="${ARCH:-$(uname -m)}" ;;
  esac
fi

mkdir -p "$OUT_DIR"
OUT_DIR_ABS="$(cd "$OUT_DIR" && pwd)"

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

DMG_STAGE="$STAGE/dmg"
APP_DIR="$DMG_STAGE/RemoteHarnessMCP.app"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

if [[ -f "$REPO_ROOT/assets/icons/rhm-app.icns" ]]; then
  cp "$REPO_ROOT/assets/icons/rhm-app.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
fi
if [[ -f "$REPO_ROOT/install.sh" ]]; then
  install -m 0755 "$REPO_ROOT/install.sh" "$APP_DIR/Contents/Resources/install.sh"
fi
if [[ -f "$REPO_ROOT/scripts/install-macos-hid.sh" ]]; then
  install -m 0755 "$REPO_ROOT/scripts/install-macos-hid.sh" "$APP_DIR/Contents/Resources/install-macos-hid.sh"
fi

assemble_binary() {
  local bin_name="$1"
  local dest="$APP_DIR/Contents/MacOS/$bin_name"
  if [[ -n "$X64_DIR" && -n "$ARM64_DIR" ]]; then
    local x64_bin="$X64_DIR/$bin_name"
    local arm64_bin="$ARM64_DIR/$bin_name"
    [[ -f "$x64_bin" ]] || { echo "ERROR: missing $x64_bin" >&2; exit 1; }
    [[ -f "$arm64_bin" ]] || { echo "ERROR: missing $arm64_bin" >&2; exit 1; }
    lipo -create -output "$dest" "$x64_bin" "$arm64_bin"
  else
    local src_dir="${BIN_DIR:-${X64_DIR:-$ARM64_DIR}}"
    local src_bin="$src_dir/$bin_name"
    [[ -f "$src_bin" ]] || { echo "ERROR: missing $src_bin" >&2; exit 1; }
    cp "$src_bin" "$dest"
  fi
  chmod 0755 "$dest"
}

assemble_binary "rhm-desktop"
ln -sfn "rhm-desktop" "$APP_DIR/Contents/MacOS/rhm-node"
ln -sfn "rhm-desktop" "$APP_DIR/Contents/MacOS/rhm"

cat > "$APP_DIR/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Remote Harness MCP</string>
    <key>CFBundleExecutable</key>
    <string>rhm-desktop</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.LevRa7.rhm</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Remote Harness MCP</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Remote Harness MCP uses the local network for Tailscale Funnel connectivity and local MCP server discovery.</string>
    <key>NSQuitAlwaysKeepsWindows</key>
    <false/>
</dict>
</plist>
PLIST

# Sign binaries and bundles using a stable Developer ID identity when provided
# (RHM_CODESIGN_IDENTITY / --codesign-identity) so macOS TCC Accessibility &
# Screen Recording grants persist across updates; fall back to ad-hoc ("-").
sign_target() {
  local target="$1"
  if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
    codesign --force --sign - "$target" >/dev/null 2>&1 || true
  else
    codesign --force --options runtime --timestamp --sign "$CODESIGN_IDENTITY" "$target"
  fi
}

sign_target "$APP_DIR/Contents/MacOS/rhm-desktop"
sign_target "$APP_DIR"

# Copy standalone CLI binaries for direct release / self-updater consumption
copy_cli_asset() {
  local src_dir="$1"
  local arch_name="$2"
  if [[ -f "$src_dir/rhm-node" ]]; then
    install -m 0755 "$src_dir/rhm-node" "$OUT_DIR_ABS/rhm-node-macos-${arch_name}"
  elif [[ -f "$src_dir/rhm-desktop" ]]; then
    install -m 0755 "$src_dir/rhm-desktop" "$OUT_DIR_ABS/rhm-node-macos-${arch_name}"
  fi
}

if [[ -n "$X64_DIR" ]]; then
  copy_cli_asset "$X64_DIR" "x86_64"
fi
if [[ -n "$ARM64_DIR" ]]; then
  copy_cli_asset "$ARM64_DIR" "aarch64"
fi
if [[ -z "$X64_DIR" && -z "$ARM64_DIR" ]]; then
  copy_cli_asset "$BIN_DIR" "${DMG_LABEL}"
fi

# Standard drag-and-drop DMG layout + branded Installer app bundle
ln -s /Applications "$DMG_STAGE/Applications"

if [[ -f "$REPO_ROOT/assets/icons/rhm-installer.icns" ]]; then
  cp "$REPO_ROOT/assets/icons/rhm-installer.icns" "$DMG_STAGE/.VolumeIcon.icns"
  if command -v SetFile >/dev/null 2>&1; then
    SetFile -a C "$DMG_STAGE" || true
  fi
fi

INSTALLER_APP="$DMG_STAGE/Install Remote Harness MCP.app"
mkdir -p "$INSTALLER_APP/Contents/MacOS" "$INSTALLER_APP/Contents/Resources"

if [[ -f "$REPO_ROOT/assets/icons/rhm-installer.icns" ]]; then
  cp "$REPO_ROOT/assets/icons/rhm-installer.icns" "$INSTALLER_APP/Contents/Resources/AppIcon.icns"
elif [[ -f "$REPO_ROOT/assets/icons/rhm-app.icns" ]]; then
  cp "$REPO_ROOT/assets/icons/rhm-app.icns" "$INSTALLER_APP/Contents/Resources/AppIcon.icns"
fi

cat > "$INSTALLER_APP/Contents/MacOS/rhm-macos-installer" <<'INST'
#!/usr/bin/env bash
set -euo pipefail

BUNDLE_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
DMG_ROOT="$(cd "$BUNDLE_DIR/.." && pwd)"
SRC_APP="$DMG_ROOT/RemoteHarnessMCP.app"
APP_PATH="/Applications/RemoteHarnessMCP.app"

if [[ ! -d "$APP_PATH" && -d "$SRC_APP" ]]; then
  APP_PATH="$SRC_APP"
fi

INSTALL_SH="$APP_PATH/Contents/Resources/install.sh"
if [[ ! -x "$INSTALL_SH" ]]; then
  osascript -e 'display alert "Remote Harness MCP Installer" message "install.sh not found inside RemoteHarnessMCP.app" as critical' >/dev/null 2>&1 || true
  exit 1
fi

HID_FLAG=""
if [[ -t 0 ]]; then
  for arg in "$@"; do
    if [[ "$arg" == "--install-hid-driver" ]]; then
      HID_FLAG="--install-hid-driver"
    fi
  done
  "$INSTALL_SH" --binary "$APP_PATH/Contents/MacOS/rhm-node" --desktop-app "$APP_PATH" ${HID_FLAG:+$HID_FLAG}
else
  # Opt-in virtual HID driver prompt (default button skips HID driver)
  HID_CHOICE="$(osascript -e 'display dialog "Install optional macOS Virtual HID driver (Karabiner DriverKit)?\n\nDefault: Skip (standard Accessibility input works without a driver)." buttons {"Skip (Recommended)", "Install HID Driver"} default button "Skip (Recommended)" with title "Remote Harness MCP Installer"' -e 'button returned of result' 2>/dev/null || echo "Skip (Recommended)")"
  if [[ "$HID_CHOICE" == "Install HID Driver" ]]; then
    HID_FLAG="--install-hid-driver"
  fi
  osascript - "$INSTALL_SH" "$APP_PATH" "$HID_FLAG" <<'OSA'
on run argv
  set installSh to quoted form of (item 1 of argv)
  set appPath to quoted form of (item 2 of argv)
  set nodeBin to quoted form of ((item 2 of argv) & "/Contents/MacOS/rhm-node")
  set hidFlag to item 3 of argv
  set extraArgs to ""
  if hidFlag is not "" then
    set extraArgs to " " & hidFlag
  end if
  tell application "Terminal"
    activate
    do script (installSh & " --binary " & nodeBin & " --desktop-app " & appPath & extraArgs)
  end tell
end run
OSA
fi
INST
chmod 0755 "$INSTALLER_APP/Contents/MacOS/rhm-macos-installer"

cat > "$INSTALLER_APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Install Remote Harness MCP</string>
    <key>CFBundleExecutable</key>
    <string>rhm-macos-installer</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.LevRa7.rhm.installer</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Install Remote Harness MCP</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Remote Harness MCP uses the local network for Tailscale Funnel connectivity and local MCP server discovery.</string>
    <key>NSQuitAlwaysKeepsWindows</key>
    <false/>
</dict>
</plist>
PLIST
if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  codesign --force --deep --sign - "$INSTALLER_APP" >/dev/null 2>&1 || true
else
  codesign --force --deep --options runtime --timestamp --sign "$CODESIGN_IDENTITY" "$INSTALLER_APP"
fi

DMG_PATH="$OUT_DIR_ABS/RemoteHarnessMCP-macOS-${DMG_LABEL}.dmg"
DMG_SIZE_MB=$(( $(du -sm "$DMG_STAGE" | awk '{print $1}') + 64 ))
hdiutil create \
  -volname "RemoteHarnessMCP" \
  -srcfolder "$DMG_STAGE" \
  -fs HFS+ \
  -size "${DMG_SIZE_MB}m" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

if [[ "$CODESIGN_IDENTITY" != "-" ]]; then
  codesign --force --timestamp --sign "$CODESIGN_IDENTITY" "$DMG_PATH"
  if [[ -n "$NOTARY_PROFILE" ]] && command -v xcrun >/dev/null 2>&1; then
    echo "Submitting DMG for notarization with profile '$NOTARY_PROFILE'..."
    xcrun notarytool submit "$DMG_PATH" --keychain-profile "$NOTARY_PROFILE" --wait
    xcrun stapler staple "$DMG_PATH"
  fi
fi

(
  cd "$OUT_DIR_ABS"
  shasum -a 256 "RemoteHarnessMCP-macOS-${DMG_LABEL}.dmg" rhm-node-macos-* 2>/dev/null > SHA256SUMS-macos.txt || true
)

echo "Built $APP_DIR and $DMG_PATH"
ls -lh "$OUT_DIR_ABS"
