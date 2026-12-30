#!/usr/bin/env bash
set -euo pipefail

# Remote Harness MCP — Optional Linux Virtual HID (/dev/uinput) Setup Helper
# Configures udev permissions for /dev/uinput (group: rhm-input, mode: 0660).
# Opt-in only; not executed unless explicitly requested by the user.

GROUP_NAME="rhm-input"
UDEV_RULE_DST="/etc/udev/rules.d/99-rhm-uinput.rules"
MODULES_DST="/etc/modules-load.d/rhm-uinput.conf"
ACTION=""
TARGET_USER="${SUDO_USER:-${USER:-}}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  cat <<'EOF'
Usage: install-linux-hid.sh [--install | --uninstall | --status] [--user <username>]

Options:
  --install           Install udev rule, modules-load.d config, create rhm-input group,
                      add user to rhm-input, load uinput, and reload udev rules (requires root/sudo)
  --uninstall         Remove udev rule and modules-load.d config (requires root/sudo)
  --status            Check /dev/uinput availability and current user permissions
  --user <username>   Target username to add to rhm-input group (default: $SUDO_USER or $USER)
  -h, --help          Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install)   ACTION="install"; shift ;;
    --uninstall) ACTION="uninstall"; shift ;;
    --status)    ACTION="status"; shift ;;
    --user)      TARGET_USER="${2:-}"; shift 2 ;;
    -h|--help)   usage; exit 0 ;;
    *)           echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$ACTION" ]]; then
  ACTION="status"
fi

do_status() {
  echo "Remote Harness MCP — Linux /dev/uinput HID Status"
  if [[ -e /dev/uinput ]]; then
    ls -l /dev/uinput
    if [[ -r /dev/uinput && -w /dev/uinput ]]; then
      echo "Status: READY (current user has read/write access to /dev/uinput)"
    else
      echo "Status: PERMISSION_DENIED (run: sudo $0 --install, then re-login)"
    fi
  else
    echo "Status: MISSING (/dev/uinput not loaded; run: sudo modprobe uinput)"
  fi
  if [[ -f "$UDEV_RULE_DST" ]]; then
    echo "udev rule: installed ($UDEV_RULE_DST)"
  else
    echo "udev rule: not installed"
  fi
}

require_root() {
  if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
    if command -v sudo >/dev/null 2>&1; then
      exec sudo "$0" "$@"
    else
      echo "ERROR: root privileges required for --${ACTION}" >&2
      exit 1
    fi
  fi
}

do_install() {
  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    groupadd --system "$GROUP_NAME"
    echo "[ OK ] Created system group: $GROUP_NAME"
  fi

  local rule_src=""
  if [[ -f "${SCRIPT_DIR}/99-rhm-uinput.rules" ]]; then
    rule_src="${SCRIPT_DIR}/99-rhm-uinput.rules"
  elif [[ -f "${SCRIPT_DIR}/../packaging/linux/99-rhm-uinput.rules" ]]; then
    rule_src="${SCRIPT_DIR}/../packaging/linux/99-rhm-uinput.rules"
  fi

  mkdir -p "$(dirname "$UDEV_RULE_DST")" "$(dirname "$MODULES_DST")"
  if [[ -n "$rule_src" ]]; then
    install -m 0644 "$rule_src" "$UDEV_RULE_DST"
  else
    cat > "$UDEV_RULE_DST" <<'RULE'
# Remote Harness MCP — Optional Virtual HID (/dev/uinput) access rule
KERNEL=="uinput", SUBSYSTEM=="misc", MODE="0660", GROUP="rhm-input", OPTIONS+="static_node=uinput"
RULE
    chmod 0644 "$UDEV_RULE_DST"
  fi
  echo "[ OK ] Installed udev rule: $UDEV_RULE_DST"

  printf 'uinput\n' > "$MODULES_DST"
  chmod 0644 "$MODULES_DST"
  echo "[ OK ] Installed modules-load config: $MODULES_DST"

  if [[ -n "$TARGET_USER" && "$TARGET_USER" != "root" ]] && id "$TARGET_USER" >/dev/null 2>&1; then
    usermod -aG "$GROUP_NAME" "$TARGET_USER"
    echo "[ OK ] Added user '${TARGET_USER}' to group '${GROUP_NAME}' (log out and back in for group change to take effect)"
  fi

  if command -v modprobe >/dev/null 2>&1; then
    modprobe uinput || true
  fi
  if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules || true
    udevadm trigger /dev/uinput || true
  fi
  echo "[ OK ] Linux /dev/uinput HID access configured."
}

do_uninstall() {
  rm -f "$UDEV_RULE_DST" "$MODULES_DST"
  if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules || true
    udevadm trigger /dev/uinput || true
  fi
  echo "[ OK ] Removed $UDEV_RULE_DST and $MODULES_DST"
}

case "$ACTION" in
  status)
    do_status
    ;;
  install)
    require_root --install ${TARGET_USER:+--user "$TARGET_USER"}
    do_install
    ;;
  uninstall)
    require_root --uninstall
    do_uninstall
    ;;
esac
