#!/usr/bin/env bash
set -euo pipefail

# Remote Harness MCP — Standalone Linux / WSL / macOS / Termux Installer
# Repository: https://github.com/LevRa7/remote-harness-mcp-rs

REPO="LevRa7/remote-harness-mcp-rs"
GITHUB_API_LATEST="https://api.github.com/repos/${REPO}/releases/latest"
PATH_MARKER="# remote-harness-mcp"
SERVICE_NAME="rhm-node.service"
MACOS_LAUNCHD_LABEL="io.github.LevRa7.rhm"

# ---------------------------------------------------------------------------
# Defaults & CLI state
# ---------------------------------------------------------------------------
LANG_CODE=""
BINARY_PATH=""
DESKTOP_BINARY_PATH=""
DESKTOP_APP_PATH=""
FROM_SOURCE=0
INSTALL_DIR=""
PORT="18096"
MODE=""
NO_SERVICE=0
INSTALL_HID_DRIVER=0
ASSUME_YES=0
UNINSTALL=0
SHOW_HELP=0

# Resolve directory containing this script (handles stdin / curl | bash safely)
SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

# Bash 3.2-safe lowercase helper (for macOS stock bash compatibility)
to_lower() {
  printf '%s' "$1" | tr '[:upper:]' '[:lower:]'
}

# ---------------------------------------------------------------------------
# Language detection (RHM_LANG -> LC_ALL -> LANG)
# ---------------------------------------------------------------------------
detect_lang() {
  local raw
  raw="$(to_lower "${RHM_LANG:-${LC_ALL:-${LANG:-en}}}")"
  if [[ "$raw" == ru* ]]; then
    LANG_CODE="ru"
  else
    LANG_CODE="en"
  fi
}

# Pre-scan --lang so --help and argument errors use the requested language
prescan_lang() {
  local prev=""
  local arg
  for arg in "$@"; do
    if [[ "$prev" == "--lang" ]]; then
      LANG_CODE="$(to_lower "$arg")"
      prev=""
      continue
    fi
    case "$arg" in
      --lang=*)
        LANG_CODE="$(to_lower "${arg#--lang=}")"
        ;;
      --lang)
        prev="--lang"
        ;;
    esac
  done
  if [[ -z "$LANG_CODE" ]]; then
    detect_lang
  fi
  if [[ "$LANG_CODE" != "en" && "$LANG_CODE" != "ru" ]]; then
    LANG_CODE="en"
  fi
}

msg() {
  local en="$1"
  local ru="$2"
  if [[ "$LANG_CODE" == "ru" ]]; then
    printf '%s' "$ru"
  else
    printf '%s' "$en"
  fi
}

# ---------------------------------------------------------------------------
# Color & logging helpers
# ---------------------------------------------------------------------------
if [[ -t 1 && -z "${NO_COLOR:-}" ]]; then
  C_RESET=$'\033[0m'
  C_BOLD=$'\033[1m'
  C_BLUE=$'\033[34m'
  C_GREEN=$'\033[32m'
  C_YELLOW=$'\033[33m'
  C_RED=$'\033[31m'
  C_CYAN=$'\033[36m'
else
  C_RESET=""
  C_BOLD=""
  C_BLUE=""
  C_GREEN=""
  C_YELLOW=""
  C_RED=""
  C_CYAN=""
fi

info() { printf '%s[INFO]%s %s\n' "$C_BLUE" "$C_RESET" "$*"; }
ok()   { printf '%s[ OK ]%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '%s[WARN]%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
err()  { printf '%s[ERR ]%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; }
die()  { err "$*"; exit 1; }

# ---------------------------------------------------------------------------
# Usage / Help
# ---------------------------------------------------------------------------
print_help() {
  if [[ "$LANG_CODE" == "ru" ]]; then
    cat <<'EOF'
Remote Harness MCP — Установщик для Linux / WSL / macOS / Termux

Использование:
  ./install.sh [ПАРАМЕТРЫ]

Параметры:
  --binary <путь>                 Установить из локального бинарника rhm-node
  --desktop-binary <путь>         Установить также локальный бинарник rhm-desktop (macOS)
  --desktop-app <путь>            Установить готовый RemoteHarnessMCP.app (macOS)
  --from-source                   Собрать из исходников (cargo build --release)
  --install-dir <каталог>         Целевой каталог установки (по умолчанию: ~/.local/bin или $PREFIX/bin в Termux)
  --port <порт>                   Порт узла (по умолчанию: 18096)
  --mode <opentunnel|funnel|cloudflare|localhost>
                                  Режим туннеля (в режиме --yes по умолчанию: localhost)
  --no-service                    Не создавать сервис автозапуска (systemd / LaunchAgent)
  --install-hid-driver            [Опционально] Настроить виртуальный HID-ввод (/dev/uinput на Linux)
  -y, --yes                       Неинтерактивный режим без запросов ввода
  --uninstall                     Удалить rhm-node, симлинк rhm, .app и сервис автозапуска
  --lang <en|ru>                  Язык интерфейса (en или ru)
  -h, --help                      Показать эту справку

Примеры:
  ./install.sh --yes
  ./install.sh --from-source --mode funnel --yes
  ./install.sh --binary ./target/release/rhm-node --port 18096 --yes
  ./install.sh --uninstall --yes
EOF
  else
    cat <<'EOF'
Remote Harness MCP — Installer for Linux / WSL / macOS / Termux

Usage:
  ./install.sh [OPTIONS]

Options:
  --binary <path>                 Install from an existing local rhm-node binary
  --desktop-binary <path>         Also install a local rhm-desktop binary (macOS)
  --desktop-app <path>            Install an existing RemoteHarnessMCP.app bundle (macOS)
  --from-source                   Build from source (cargo build --release)
  --install-dir <dir>             Target bin directory (default: ~/.local/bin, or $PREFIX/bin on Termux)
  --port <port>                   Node listen port (default: 18096)
  --mode <opentunnel|funnel|cloudflare|localhost>
                                  Tunnel exposure mode (default in --yes mode: localhost)
  --no-service                    Skip creating the autostart service (systemd / LaunchAgent)
  --install-hid-driver            [Opt-in] Configure virtual HID input (/dev/uinput on Linux)
  -y, --yes                       Non-interactive mode (no stdin prompts)
  --uninstall                     Stop autostart service, remove rhm symlink, .app, and binaries
  --lang <en|ru>                  Output language (en or ru)
  -h, --help                      Show this help message

Examples:
  ./install.sh --yes
  ./install.sh --from-source --mode funnel --yes
  ./install.sh --binary ./target/release/rhm-node --port 18096 --yes
  ./install.sh --uninstall --yes
EOF
  fi
}

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------
parse_args() {
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --binary)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --binary" "Не указано значение для --binary")"
        BINARY_PATH="$2"
        shift 2
        ;;
      --binary=*)
        BINARY_PATH="${1#--binary=}"
        shift
        ;;
      --desktop-binary)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --desktop-binary" "Не указано значение для --desktop-binary")"
        DESKTOP_BINARY_PATH="$2"
        shift 2
        ;;
      --desktop-binary=*)
        DESKTOP_BINARY_PATH="${1#--desktop-binary=}"
        shift
        ;;
      --desktop-app)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --desktop-app" "Не указано значение для --desktop-app")"
        DESKTOP_APP_PATH="$2"
        shift 2
        ;;
      --desktop-app=*)
        DESKTOP_APP_PATH="${1#--desktop-app=}"
        shift
        ;;
      --from-source)
        FROM_SOURCE=1
        shift
        ;;
      --install-dir)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --install-dir" "Не указано значение для --install-dir")"
        INSTALL_DIR="$2"
        shift 2
        ;;
      --install-dir=*)
        INSTALL_DIR="${1#--install-dir=}"
        shift
        ;;
      --port)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --port" "Не указано значение для --port")"
        PORT="$2"
        shift 2
        ;;
      --port=*)
        PORT="${1#--port=}"
        shift
        ;;
      --mode)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --mode" "Не указано значение для --mode")"
        MODE="$(to_lower "$2")"
        shift 2
        ;;
      --mode=*)
        MODE="$(to_lower "${1#--mode=}")"
        shift
        ;;
      --no-service)
        NO_SERVICE=1
        shift
        ;;
      --install-hid-driver)
        INSTALL_HID_DRIVER=1
        shift
        ;;
      -y|--yes)
        ASSUME_YES=1
        shift
        ;;
      --uninstall)
        UNINSTALL=1
        shift
        ;;
      --lang)
        [[ $# -ge 2 ]] || die "$(msg "Missing value for --lang" "Не указано значение для --lang")"
        LANG_CODE="$(to_lower "$2")"
        [[ "$LANG_CODE" == "en" || "$LANG_CODE" == "ru" ]] || \
          die "$(msg "Invalid --lang value: $2 (expected en or ru)" "Недопустимое значение --lang: $2 (ожидается en или ru)")"
        shift 2
        ;;
      --lang=*)
        LANG_CODE="$(to_lower "${1#--lang=}")"
        [[ "$LANG_CODE" == "en" || "$LANG_CODE" == "ru" ]] || \
          die "$(msg "Invalid --lang value: $LANG_CODE (expected en or ru)" "Недопустимое значение --lang: $LANG_CODE (ожидается en или ru)")"
        shift
        ;;
      -h|--help)
        SHOW_HELP=1
        shift
        ;;
      *)
        die "$(msg "Unknown option: $1 (use --help for usage)" "Неизвестный параметр: $1 (используйте --help для справки)")"
        ;;
    esac
  done
}

validate_args() {
  if ! [[ "$PORT" =~ ^[0-9]+$ ]] || (( PORT < 1 || PORT > 65535 )); then
    die "$(msg "Invalid port: $PORT (expected 1-65535)" "Недопустимый порт: $PORT (ожидается 1-65535)")"
  fi

  if [[ -n "$MODE" ]]; then
    case "$MODE" in
      opentunnel|funnel|cloudflare|localhost) ;;
      *)
        die "$(msg "Invalid --mode value: $MODE (expected opentunnel, funnel, cloudflare, or localhost)" "Недопустимое значение --mode: $MODE (ожидается opentunnel, funnel, cloudflare или localhost)")"
        ;;
    esac
  fi

  if [[ -n "$BINARY_PATH" && "$FROM_SOURCE" -eq 1 ]]; then
    die "$(msg "Cannot combine --binary and --from-source" "Нельзя одновременно указывать --binary и --from-source")"
  fi

  if [[ -n "$DESKTOP_BINARY_PATH" && -n "$DESKTOP_APP_PATH" ]]; then
    die "$(msg "Cannot combine --desktop-binary and --desktop-app" "Нельзя одновременно указывать --desktop-binary и --desktop-app")"
  fi
}

# ---------------------------------------------------------------------------
# Platform detection
# ---------------------------------------------------------------------------
OS_TYPE=""
ARCH_TYPE=""
IS_WSL=0
IS_TERMUX=0

detect_platform() {
  local raw_os raw_arch
  raw_os="$(to_lower "$(uname -s 2>/dev/null || echo unknown)")"
  raw_arch="$(uname -m 2>/dev/null || echo unknown)"

  case "$raw_os" in
    linux*)  OS_TYPE="linux" ;;
    darwin*) OS_TYPE="darwin" ;;
    *)
      die "$(msg "Unsupported OS: $raw_os (supported: Linux, macOS, WSL, Termux)" "Неподдерживаемая ОС: $raw_os (поддерживаются: Linux, macOS, WSL, Termux)")"
      ;;
  esac

  case "$raw_arch" in
    x86_64|amd64)   ARCH_TYPE="x86_64" ;;
    aarch64|arm64)  ARCH_TYPE="aarch64" ;;
    *)
      die "$(msg "Unsupported architecture: $raw_arch (supported: x86_64, aarch64)" "Неподдерживаемая архитектура: $raw_arch (поддерживаются: x86_64, aarch64)")"
      ;;
  esac

  if [[ -r /proc/version ]] && grep -qi microsoft /proc/version 2>/dev/null; then
    IS_WSL=1
  fi

  if [[ -n "${TERMUX_VERSION:-}" ]] || [[ "${PREFIX:-}" == *"com.termux"* ]]; then
    IS_TERMUX=1
  fi

  if [[ -z "$INSTALL_DIR" ]]; then
    if [[ "$IS_TERMUX" -eq 1 && -n "${PREFIX:-}" ]]; then
      INSTALL_DIR="${PREFIX}/bin"
    else
      INSTALL_DIR="${HOME}/.local/bin"
    fi
  fi
}

# ---------------------------------------------------------------------------
# Interactive helpers
# ---------------------------------------------------------------------------
prompt_yes_no() {
  local prompt_text="$1"
  local default_yes="${2:-1}"
  if [[ "$ASSUME_YES" -eq 1 || ! -t 0 ]]; then
    return $(( default_yes == 1 ? 0 : 1 ))
  fi

  local hint="[Y/n]"
  [[ "$default_yes" -eq 0 ]] && hint="[y/N]"

  local reply=""
  read -r -p "${prompt_text} ${hint}: " reply || true
  reply="$(to_lower "$reply")"
  if [[ -z "$reply" ]]; then
    return $(( default_yes == 1 ? 0 : 1 ))
  fi
  case "$reply" in
    y|yes|д|да) return 0 ;;
    *)          return 1 ;;
  esac
}

choose_mode() {
  if [[ -n "$MODE" ]]; then
    return 0
  fi
  if [[ "$ASSUME_YES" -eq 1 || ! -t 0 ]]; then
    MODE="localhost"
    return 0
  fi

  printf '\n%s\n' "$(msg "Select tunnel exposure mode:" "Выберите режим доступа / туннеля:")"
  printf '  1) opentunnel  — %s\n' "$(msg "OpenTunnel E2EE (stable HTTPS URL, no account required)" "OpenTunnel E2EE (постоянный HTTPS URL, без аккаунта)")"
  printf '  2) funnel      — %s\n' "$(msg "Tailscale Funnel (stable HTTPS URL)" "Tailscale Funnel (постоянный HTTPS URL)")"
  printf '  3) cloudflare  — %s\n' "$(msg "Cloudflare Quick Tunnel (*.trycloudflare.com)" "Cloudflare Quick Tunnel (*.trycloudflare.com)")"
  printf '  4) localhost   — %s\n' "$(msg "Local machine only" "Только локально")"

  local choice=""
  read -r -p "$(msg "Choice [1-4, default 1]: " "Выбор [1-4, по умолчанию 1]: ")" choice || true
  choice="$(to_lower "$choice")"
  case "$choice" in
    ""|1|opentunnel) MODE="opentunnel" ;;
    2|funnel)        MODE="funnel" ;;
    3|cloudflare)    MODE="cloudflare" ;;
    4|localhost)     MODE="localhost" ;;
    *)
      warn "$(msg "Unrecognized choice '$choice', defaulting to opentunnel." "Нераспознанный выбор '$choice', используется opentunnel.")"
      MODE="opentunnel"
      ;;
  esac
}

# ---------------------------------------------------------------------------
# Systemd detection
# ---------------------------------------------------------------------------
has_systemd_user() {
  if [[ "$OS_TYPE" != "linux" || "$IS_TERMUX" -eq 1 ]]; then
    return 1
  fi
  if ! command -v systemctl >/dev/null 2>&1; then
    return 1
  fi
  if systemctl --user show-environment >/dev/null 2>&1; then
    return 0
  fi
  return 1
}

# ---------------------------------------------------------------------------
# Uninstall flow
# ---------------------------------------------------------------------------
do_uninstall() {
  local removed_any=0
  local unit_file="${HOME}/.config/systemd/user/${SERVICE_NAME}"
  local mac_plist="${HOME}/Library/LaunchAgents/${MACOS_LAUNCHD_LABEL}.plist"
  local bin_file="${INSTALL_DIR}/rhm-node"
  local desktop_bin="${INSTALL_DIR}/rhm-desktop"
  local link_file="${INSTALL_DIR}/rhm"

  info "$(msg "Uninstalling Remote Harness MCP..." "Удаление Remote Harness MCP...")"

  if [[ "$OS_TYPE" == "darwin" ]]; then
    if [[ -f "$mac_plist" ]]; then
      launchctl bootout "gui/$(id -u)" "$mac_plist" >/dev/null 2>&1 || \
        launchctl unload -w "$mac_plist" >/dev/null 2>&1 || true
      rm -f "$mac_plist"
      ok "$(msg "Removed macOS LaunchAgent: $mac_plist" "Удалён агент автозапуска macOS: $mac_plist")"
      removed_any=1
    fi

    local app_candidate
    for app_candidate in "/Applications/RemoteHarnessMCP.app" "${HOME}/Applications/RemoteHarnessMCP.app"; do
      if [[ -d "$app_candidate" ]]; then
        rm -rf "$app_candidate"
        ok "$(msg "Removed app bundle: $app_candidate" "Удалено приложение: $app_candidate")"
        removed_any=1
      fi
    done
  fi

  if has_systemd_user; then
    if systemctl --user list-unit-files "$SERVICE_NAME" >/dev/null 2>&1; then
      systemctl --user stop "$SERVICE_NAME" >/dev/null 2>&1 || true
      systemctl --user disable "$SERVICE_NAME" >/dev/null 2>&1 || true
      ok "$(msg "Stopped and disabled systemd user service: $SERVICE_NAME" "Остановлен и отключён пользовательский сервис systemd: $SERVICE_NAME")"
      removed_any=1
    fi
  fi

  if [[ -f "$unit_file" ]]; then
    rm -f "$unit_file"
    ok "$(msg "Removed systemd unit: $unit_file" "Удалён юнит systemd: $unit_file")"
    if has_systemd_user; then
      systemctl --user daemon-reload >/dev/null 2>&1 || true
    fi
    removed_any=1
  fi

  if [[ -L "$link_file" || -f "$link_file" ]]; then
    rm -f "$link_file"
    ok "$(msg "Removed symlink: $link_file" "Удалён симлинк: $link_file")"
    removed_any=1
  fi

  if [[ -L "$desktop_bin" || -f "$desktop_bin" ]]; then
    rm -f "$desktop_bin"
    ok "$(msg "Removed desktop binary/link: $desktop_bin" "Удалён бинарник/симлинк rhm-desktop: $desktop_bin")"
    removed_any=1
  fi

  if [[ -f "$bin_file" ]]; then
    rm -f "$bin_file"
    ok "$(msg "Removed binary: $bin_file" "Удалён бинарник: $bin_file")"
    removed_any=1
  fi

  printf '\n'
  if [[ "$removed_any" -eq 1 ]]; then
    ok "$(msg "Remote Harness MCP has been uninstalled." "Remote Harness MCP успешно удалён.")"
  else
    warn "$(msg "Nothing to remove in ${INSTALL_DIR} (no installed binary, symlink, or service found)." "Нечего удалять в ${INSTALL_DIR} (бинарник, симлинк и сервис не найдены).")"
  fi
}

# ---------------------------------------------------------------------------
# Binary acquisition (local binary / source build / local build / GitHub release)
# ---------------------------------------------------------------------------
TMP_DIR=""
cleanup() {
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

find_repo_dir() {
  if [[ -n "$SCRIPT_DIR" && -f "${SCRIPT_DIR}/Cargo.toml" ]]; then
    printf '%s' "$SCRIPT_DIR"
    return 0
  fi
  if [[ -f "${PWD}/Cargo.toml" ]]; then
    printf '%s' "$PWD"
    return 0
  fi
  return 1
}

http_get() {
  local url="$1"
  local out_file="${2:-}"
  if command -v curl >/dev/null 2>&1; then
    if [[ -n "$out_file" ]]; then
      curl -fsSL --retry 2 --connect-timeout 15 -o "$out_file" "$url"
    else
      curl -fsSL --retry 2 --connect-timeout 15 "$url"
    fi
  elif command -v wget >/dev/null 2>&1; then
    if [[ -n "$out_file" ]]; then
      wget -q --timeout=15 -O "$out_file" "$url"
    else
      wget -q --timeout=15 -O - "$url"
    fi
  else
    die "$(msg "Neither curl nor wget is installed. Please install one or use --binary / --from-source." "Не найден ни curl, ни wget. Установите один из них или используйте --binary / --from-source.")"
  fi
}

release_asset_name() {
  local os_label="$OS_TYPE"
  [[ "$os_label" == "darwin" ]] && os_label="macos"
  printf 'rhm-node-%s-%s' "$os_label" "$ARCH_TYPE"
}

verify_sha256_if_available() {
  local bin_file="$1"
  local sums_url="$2"
  local asset_name="$3"

  [[ -n "$sums_url" ]] || return 0

  local sha_cmd=""
  if command -v sha256sum >/dev/null 2>&1; then
    sha_cmd="sha256sum"
  elif command -v shasum >/dev/null 2>&1; then
    sha_cmd="shasum -a 256"
  else
    return 0
  fi

  local sums_file="${TMP_DIR}/SHA256SUMS"
  if ! http_get "$sums_url" "$sums_file" 2>/dev/null; then
    return 0
  fi

  local expected actual
  expected="$(awk -v name="$asset_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$sums_file" || true)"
  [[ -n "$expected" ]] || return 0

  actual="$($sha_cmd "$bin_file" | awk '{print $1}')"
  if [[ "$actual" != "$expected" ]]; then
    die "$(msg "SHA256 checksum mismatch for ${asset_name} (expected ${expected}, got ${actual})" "Несовпадение контрольной суммы SHA256 для ${asset_name} (ожидалось ${expected}, получено ${actual})")"
  fi
  ok "$(msg "Verified SHA256 checksum for ${asset_name}" "Контрольная сумма SHA256 для ${asset_name} подтверждена")"
}

acquire_binary() {
  local out_var="$1"
  local resolved=""

  # 1. Explicit --binary <path>
  if [[ -n "$BINARY_PATH" ]]; then
    [[ -f "$BINARY_PATH" && -r "$BINARY_PATH" ]] || \
      die "$(msg "Binary not found or not readable: $BINARY_PATH" "Бинарник не найден или недоступен для чтения: $BINARY_PATH")"
    info "$(msg "Using local binary: $BINARY_PATH" "Используется локальный бинарник: $BINARY_PATH")"
    resolved="$BINARY_PATH"
    printf -v "$out_var" '%s' "$resolved"
    return 0
  fi

  # 2. Explicit --from-source
  if [[ "$FROM_SOURCE" -eq 1 ]]; then
    local repo_dir=""
    repo_dir="$(find_repo_dir)" || \
      die "$(msg "Could not find Cargo.toml next to install.sh or in the current directory." "Не найден Cargo.toml рядом с install.sh или в текущем каталоге.")"
    command -v cargo >/dev/null 2>&1 || \
      die "$(msg "cargo is not installed. Install Rust via https://rustup.rs first." "cargo не установлен. Сначала установите Rust через https://rustup.rs.")"

    if [[ "$OS_TYPE" == "darwin" ]]; then
      info "$(msg "Building rhm-node and rhm-desktop from source in ${repo_dir}..." "Сборка rhm-node и rhm-desktop из исходников в ${repo_dir}...")"
      (cd "$repo_dir" && cargo build --release -p rhm-node -p rhm-desktop)
      if [[ -z "$DESKTOP_BINARY_PATH" && -z "$DESKTOP_APP_PATH" && -f "${repo_dir}/target/release/rhm-desktop" ]]; then
        DESKTOP_BINARY_PATH="${repo_dir}/target/release/rhm-desktop"
      fi
    else
      info "$(msg "Building rhm-node from source in ${repo_dir}..." "Сборка rhm-node из исходников в ${repo_dir}...")"
      (cd "$repo_dir" && cargo build --release -p rhm-node)
    fi
    resolved="${repo_dir}/target/release/rhm-node"
    [[ -f "$resolved" ]] || \
      die "$(msg "Build succeeded, but binary not found at ${resolved}" "Сборка завершилась, но бинарник не найден по пути ${resolved}")"
    ok "$(msg "Built binary: ${resolved}" "Собран бинарник: ${resolved}")"
    printf -v "$out_var" '%s' "$resolved"
    return 0
  fi

  # 3. Pre-built ./target/release/rhm-node next to install.sh (or in current dir)
  local local_candidate=""
  local local_desktop_candidate=""
  if [[ -n "$SCRIPT_DIR" && -f "${SCRIPT_DIR}/target/release/rhm-node" ]]; then
    local_candidate="${SCRIPT_DIR}/target/release/rhm-node"
    [[ -f "${SCRIPT_DIR}/target/release/rhm-desktop" ]] && local_desktop_candidate="${SCRIPT_DIR}/target/release/rhm-desktop"
  elif [[ -f "${PWD}/target/release/rhm-node" ]]; then
    local_candidate="${PWD}/target/release/rhm-node"
    [[ -f "${PWD}/target/release/rhm-desktop" ]] && local_desktop_candidate="${PWD}/target/release/rhm-desktop"
  fi

  if [[ -n "$local_candidate" ]]; then
    if prompt_yes_no "$(msg "Found local build at ${local_candidate}. Use it?" "Найден локально собранный бинарник ${local_candidate}. Использовать его?")" 1; then
      info "$(msg "Using local build: ${local_candidate}" "Используется локальная сборка: ${local_candidate}")"
      if [[ "$OS_TYPE" == "darwin" && -z "$DESKTOP_BINARY_PATH" && -z "$DESKTOP_APP_PATH" && -n "$local_desktop_candidate" ]]; then
        DESKTOP_BINARY_PATH="$local_desktop_candidate"
      fi
      printf -v "$out_var" '%s' "$local_candidate"
      return 0
    fi
  fi

  # 4. Download latest GitHub Release asset
  local asset_name
  asset_name="$(release_asset_name)"
  info "$(msg "Fetching latest release metadata from GitHub (${REPO})..." "Получение информации о последнем релизе с GitHub (${REPO})...")"

  local release_json=""
  if ! release_json="$(http_get "$GITHUB_API_LATEST" 2>/dev/null)"; then
    die "$(msg "No published GitHub release found for ${REPO} (or GitHub API unreachable). Use --from-source to build locally, or --binary <path> to install an existing binary." "Опубликованный релиз GitHub для ${REPO} не найден (или GitHub API недоступен). Используйте --from-source для локальной сборки или --binary <путь> для установки готового бинарника.")"
  fi

  local download_url=""
  download_url="$(printf '%s\n' "$release_json" \
    | grep -Eo '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]+"' \
    | sed -E 's/.*"([^"]+)"$/\1/' \
    | grep -E "/${asset_name}$" \
    | head -n 1 || true)"

  if [[ -z "$download_url" ]]; then
    die "$(msg "No release asset named '${asset_name}' found in the latest GitHub release of ${REPO}. Use --from-source to build locally, or --binary <path>." "В последнем релизе ${REPO} на GitHub не найден файл '${asset_name}'. Используйте --from-source для локальной сборки или --binary <путь>.")"
  fi

  local sums_url=""
  sums_url="$(printf '%s\n' "$release_json" \
    | grep -Eo '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]+"' \
    | sed -E 's/.*"([^"]+)"$/\1/' \
    | grep -E '/SHA256SUMS$' \
    | head -n 1 || true)"

  TMP_DIR="$(mktemp -d)"
  local downloaded="${TMP_DIR}/${asset_name}"
  info "$(msg "Downloading ${asset_name}..." "Загрузка ${asset_name}...")"
  http_get "$download_url" "$downloaded" || \
    die "$(msg "Failed to download ${download_url}" "Не удалось загрузить ${download_url}")"

  verify_sha256_if_available "$downloaded" "$sums_url" "$asset_name"
  printf -v "$out_var" '%s' "$downloaded"
}

# ---------------------------------------------------------------------------
# Install binary & symlink
# ---------------------------------------------------------------------------
install_binary() {
  local src_bin="$1"
  local target_bin="${INSTALL_DIR}/rhm-node"
  local target_link="${INSTALL_DIR}/rhm"

  mkdir -p "$INSTALL_DIR"

  local same_file=0
  if [[ -e "$target_bin" && "$src_bin" -ef "$target_bin" ]]; then
    same_file=1
  fi

  if [[ "$same_file" -eq 0 ]]; then
    local staged="${target_bin}.tmp.$$"
    cp "$src_bin" "$staged"
    chmod 0755 "$staged"
    mv -f "$staged" "$target_bin"
  else
    chmod 0755 "$target_bin"
  fi

  ln -sfn "rhm-node" "$target_link"
  ok "$(msg "Installed binary: ${target_bin}" "Установлен бинарник: ${target_bin}")"
  ok "$(msg "Created symlink:  ${target_link} -> rhm-node" "Создан симлинк:   ${target_link} -> rhm-node")"
}

# ---------------------------------------------------------------------------
# macOS Desktop App (.app) installation
# ---------------------------------------------------------------------------
INSTALLED_MACOS_APP=""

install_macos_desktop_app() {
  [[ "$OS_TYPE" == "darwin" ]] || return 0

  local target_apps_dir="/Applications"
  if [[ ! -w "$target_apps_dir" ]]; then
    target_apps_dir="${HOME}/Applications"
    mkdir -p "$target_apps_dir"
  fi
  local dest_app="${target_apps_dir}/RemoteHarnessMCP.app"

  if [[ -n "$DESKTOP_APP_PATH" ]]; then
    [[ -d "$DESKTOP_APP_PATH" ]] || \
      die "$(msg "Desktop app bundle not found: $DESKTOP_APP_PATH" "Пакет приложения не найден: $DESKTOP_APP_PATH")"
    local src_abs dest_abs
    src_abs="$(cd "$DESKTOP_APP_PATH" && pwd)"
    dest_abs="$(mkdir -p "$target_apps_dir" && cd "$target_apps_dir" && pwd)/RemoteHarnessMCP.app"
    if [[ "$src_abs" != "$dest_abs" ]]; then
      rm -rf "$dest_app"
      cp -R "$DESKTOP_APP_PATH" "$dest_app"
    fi
    INSTALLED_MACOS_APP="$dest_app"
  elif [[ -n "$DESKTOP_BINARY_PATH" ]]; then
    [[ -f "$DESKTOP_BINARY_PATH" ]] || \
      die "$(msg "Desktop binary not found: $DESKTOP_BINARY_PATH" "Бинарник rhm-desktop не найден: $DESKTOP_BINARY_PATH")"
    local repo_dir=""
    repo_dir="$(find_repo_dir 2>/dev/null || true)"
    local ver="0.2.3"
    if [[ -n "$repo_dir" && -f "${repo_dir}/Cargo.toml" ]]; then
      ver="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "${repo_dir}/Cargo.toml" | head -n1)"
      [[ -n "$ver" ]] || ver="0.2.3"
    fi

    local stage_app="${dest_app}.tmp.$$"
    rm -rf "$stage_app"
    mkdir -p "${stage_app}/Contents/MacOS" "${stage_app}/Contents/Resources"
    cp "$DESKTOP_BINARY_PATH" "${stage_app}/Contents/MacOS/rhm-desktop"
    chmod 0755 "${stage_app}/Contents/MacOS/rhm-desktop"
    cp "${INSTALL_DIR}/rhm-node" "${stage_app}/Contents/MacOS/rhm-node"
    chmod 0755 "${stage_app}/Contents/MacOS/rhm-node"
    ln -sfn "rhm-node" "${stage_app}/Contents/MacOS/rhm"

    if [[ -n "$repo_dir" && -f "${repo_dir}/assets/icons/rhm-app.icns" ]]; then
      cp "${repo_dir}/assets/icons/rhm-app.icns" "${stage_app}/Contents/Resources/AppIcon.icns"
    fi

    cat > "${stage_app}/Contents/Info.plist" <<PLIST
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
    <string>${MACOS_LAUNCHD_LABEL}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Remote Harness MCP</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${ver}</string>
    <key>CFBundleVersion</key>
    <string>${ver}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSQuitAlwaysKeepsWindows</key>
    <false/>
</dict>
</plist>
PLIST
    codesign --force --deep --sign - "$stage_app" >/dev/null 2>&1 || true
    rm -rf "$dest_app"
    mv "$stage_app" "$dest_app"
    INSTALLED_MACOS_APP="$dest_app"
  elif [[ -d "$dest_app" && -x "${dest_app}/Contents/MacOS/rhm-desktop" ]]; then
    INSTALLED_MACOS_APP="$dest_app"
  fi

  if [[ -n "$INSTALLED_MACOS_APP" && -x "${INSTALLED_MACOS_APP}/Contents/MacOS/rhm-desktop" ]]; then
    ln -sfn "${INSTALLED_MACOS_APP}/Contents/MacOS/rhm-desktop" "${INSTALL_DIR}/rhm-desktop"
    ok "$(msg "Installed macOS app: ${INSTALLED_MACOS_APP}" "Установлено приложение macOS: ${INSTALLED_MACOS_APP}")"
    ok "$(msg "Created symlink:     ${INSTALL_DIR}/rhm-desktop" "Создан симлинк:     ${INSTALL_DIR}/rhm-desktop")"
  fi
}

# ---------------------------------------------------------------------------
# Idempotent PATH configuration
# ---------------------------------------------------------------------------
PATH_UPDATED_FILES=()

path_already_in_rc() {
  local rc="$1"
  [[ -f "$rc" ]] || return 1
  if grep -Fq "$PATH_MARKER" "$rc" 2>/dev/null || grep -Fq "$INSTALL_DIR" "$rc" 2>/dev/null; then
    return 0
  fi
  if [[ "$INSTALL_DIR" == "${HOME}/.local/bin" ]] && grep -Eq '(\$HOME|\$\{HOME\}|~)/\.local/bin' "$rc" 2>/dev/null; then
    return 0
  fi
  return 1
}

ensure_path() {
  # On Termux, $PREFIX/bin is already in PATH by default
  if [[ "$IS_TERMUX" -eq 1 && "$INSTALL_DIR" == "${PREFIX:-}/bin" ]]; then
    return 0
  fi

  local export_line="export PATH=\"${INSTALL_DIR}:\$PATH\" ${PATH_MARKER}"
  local rc_files=()
  local any_existing=0
  local already_configured=0
  local rc

  if [[ "$OS_TYPE" == "darwin" ]]; then
    # macOS default interactive shell is zsh (~/.zshrc / ~/.zprofile)
    rc_files=("${HOME}/.zshrc" "${HOME}/.zprofile" "${HOME}/.bash_profile" "${HOME}/.bashrc")
    for rc in "${rc_files[@]}"; do
      if [[ -f "$rc" ]]; then
        any_existing=1
        if path_already_in_rc "$rc"; then
          already_configured=1
        elif [[ "$rc" == "${HOME}/.zshrc" || "$rc" == "${HOME}/.bash_profile" || "$rc" == "${HOME}/.bashrc" ]]; then
          printf '\n%s\n' "$export_line" >> "$rc"
          PATH_UPDATED_FILES+=("$rc")
        fi
      fi
    done
    if [[ "$any_existing" -eq 0 || ( "$already_configured" -eq 0 && "${#PATH_UPDATED_FILES[@]}" -eq 0 ) ]]; then
      if ! path_already_in_rc "${HOME}/.zshrc"; then
        printf '\n%s\n' "$export_line" >> "${HOME}/.zshrc"
        PATH_UPDATED_FILES+=("${HOME}/.zshrc")
      fi
    fi
  else
    rc_files=("${HOME}/.bashrc" "${HOME}/.zshrc" "${HOME}/.profile")
    for rc in "${rc_files[@]}"; do
      if [[ -f "$rc" ]]; then
        any_existing=1
        if path_already_in_rc "$rc"; then
          already_configured=1
        else
          printf '\n%s\n' "$export_line" >> "$rc"
          PATH_UPDATED_FILES+=("$rc")
        fi
      fi
    done
    if [[ "$any_existing" -eq 0 ]]; then
      printf '%s\n' "$export_line" >> "${HOME}/.profile"
      PATH_UPDATED_FILES+=("${HOME}/.profile")
    fi
  fi

  if [[ "${#PATH_UPDATED_FILES[@]}" -gt 0 ]]; then
    ok "$(msg "Added ${INSTALL_DIR} to PATH in: ${PATH_UPDATED_FILES[*]}" "Добавлен ${INSTALL_DIR} в PATH в файлах: ${PATH_UPDATED_FILES[*]}")"
  else
    info "$(msg "PATH entry already configured (${INSTALL_DIR})." "Запись PATH уже настроена (${INSTALL_DIR}).")"
  fi
}

# ---------------------------------------------------------------------------
# Optional autostart service (systemd on Linux, LaunchAgent on macOS)
# ---------------------------------------------------------------------------
SERVICE_CREATED=""
MACOS_LAUNCHD_PLIST=""

seed_macos_desktop_config_if_missing() {
  local cfg_dir="${HOME}/.config/RemoteHarnessMCP"
  local cfg_file="${cfg_dir}/config.json"
  [[ -f "$cfg_file" ]] && return 0

  local tunnel_json="opentunnel"
  case "$MODE" in
    opentunnel|"") tunnel_json="opentunnel" ;;
    cloudflare)    tunnel_json="cloudflare" ;;
    localhost)     tunnel_json="localhost" ;;
    funnel)        tunnel_json="tailscale_funnel" ;;
  esac

  mkdir -p "$cfg_dir"
  cat > "$cfg_file" <<JSON
{
  "port": ${PORT},
  "tunnel_mode": "${tunnel_json}",
  "auto_start": true,
  "onboarding_completed": true,
  "language": "${LANG_CODE}"
}
JSON
}

render_macos_launch_agent_plist() {
  local mode="$1"
  local label="$2"
  local target_path="$3"
  local log_dir="$4"
  local port="${5:-18096}"
  local mode_flag="${6:-}"
  local path_env="${7:-}"

  if [[ "$mode" == "app" ]]; then
    # Launch via LaunchServices (`open -g -a`) rather than executing the raw binary directly so
    # macOS Resume/TAL and LaunchAgent deduplicate onto the single .app bundle instance.
    # KeepAlive is intentionally omitted because `open` is a one-shot launcher exiting 0.
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/open</string>
        <string>-g</string>
        <string>-a</string>
        <string>${target_path}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>${log_dir}/rhm-desktop.out.log</string>
    <key>StandardErrorPath</key>
    <string>${log_dir}/rhm-desktop.err.log</string>
</dict>
</plist>
PLIST
  else
    local extra_arg=""
    if [[ -n "$mode_flag" ]]; then
      extra_arg="        <string>${mode_flag# }</string>"$'\n'
    fi
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${target_path}</string>
        <string>start</string>
        <string>--port</string>
        <string>${port}</string>
${extra_arg}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>${path_env}</string>
        <key>RUST_LOG</key>
        <string>info</string>
    </dict>
    <key>StandardOutPath</key>
    <string>${log_dir}/rhm-node.out.log</string>
    <key>StandardErrorPath</key>
    <string>${log_dir}/rhm-node.err.log</string>
</dict>
</plist>
PLIST
  fi
}

setup_macos_launch_agent() {
  if [[ "$NO_SERVICE" -eq 1 ]]; then
    info "$(msg "Skipping macOS LaunchAgent (--no-service)." "Создание агента автозапуска macOS пропущено (--no-service).")"
    return 0
  fi

  local launch_dir="${HOME}/Library/LaunchAgents"
  local plist_file="${launch_dir}/${MACOS_LAUNCHD_LABEL}.plist"
  if ! prompt_yes_no "$(msg "Enable automatic startup at macOS login (${plist_file})?" "Включить автозапуск при входе в macOS (${plist_file})?")" 1; then
    info "$(msg "Skipped macOS LaunchAgent." "Создание агента автозапуска macOS пропущено.")"
    return 0
  fi

  mkdir -p "$launch_dir"
  local log_dir="${HOME}/Library/Logs/RemoteHarnessMCP"
  mkdir -p "$log_dir"

  local path_env="${INSTALL_DIR}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  local mode_flag=""
  case "$MODE" in
    opentunnel) mode_flag=" --opentunnel" ;;
    funnel)     mode_flag=" --funnel" ;;
    cloudflare) mode_flag=" --cloudflare" ;;
    localhost)  mode_flag="" ;;
  esac

  if [[ -n "$INSTALLED_MACOS_APP" && -x "${INSTALLED_MACOS_APP}/Contents/MacOS/rhm-desktop" ]]; then
    seed_macos_desktop_config_if_missing
    render_macos_launch_agent_plist \
      "app" \
      "$MACOS_LAUNCHD_LABEL" \
      "$INSTALLED_MACOS_APP" \
      "$log_dir" > "$plist_file"
  else
    render_macos_launch_agent_plist \
      "headless" \
      "$MACOS_LAUNCHD_LABEL" \
      "${INSTALL_DIR}/rhm-node" \
      "$log_dir" \
      "$PORT" \
      "$mode_flag" \
      "$path_env" > "$plist_file"
  fi

  local uid_num
  uid_num="$(id -u)"
  launchctl bootout "gui/${uid_num}" "$plist_file" >/dev/null 2>&1 || \
    launchctl unload -w "$plist_file" >/dev/null 2>&1 || true
  if ! launchctl bootstrap "gui/${uid_num}" "$plist_file" >/dev/null 2>&1; then
    launchctl load -w "$plist_file" >/dev/null 2>&1 || true
  fi

  SERVICE_CREATED="$plist_file"
  MACOS_LAUNCHD_PLIST="$plist_file"
  ok "$(msg "Enabled macOS LaunchAgent: ${plist_file}" "Включён автозапуск macOS LaunchAgent: ${plist_file}")"
}

setup_service() {
  if [[ "$OS_TYPE" == "darwin" ]]; then
    setup_macos_launch_agent
  else
    setup_systemd_service
  fi
}

setup_systemd_service() {
  if [[ "$NO_SERVICE" -eq 1 ]]; then
    info "$(msg "Skipping systemd user service (--no-service)." "Создание сервиса systemd пропущено (--no-service).")"
    return 0
  fi

  if ! has_systemd_user; then
    if [[ "$IS_WSL" -eq 1 ]]; then
      info "$(msg "WSL without active systemd user session detected; skipping systemd unit." "Обнаружен WSL без активного systemd --user; создание юнита пропущено.")"
    elif [[ "$OS_TYPE" == "darwin" ]]; then
      info "$(msg "macOS detected; skipping systemd user service." "Обнаружена macOS; создание сервиса systemd пропущено.")"
    elif [[ "$IS_TERMUX" -eq 1 ]]; then
      info "$(msg "Termux detected; skipping systemd user service." "Обнаружен Termux; создание сервиса systemd пропущено.")"
    else
      info "$(msg "systemd user session unavailable; skipping service creation." "Пользовательская сессия systemd недоступна; создание сервиса пропущено.")"
    fi
    return 0
  fi

  if ! prompt_yes_no "$(msg "Create systemd user service (~/.config/systemd/user/${SERVICE_NAME})?" "Создать пользовательский сервис systemd (~/.config/systemd/user/${SERVICE_NAME})?")" 1; then
    info "$(msg "Skipped systemd user service." "Создание сервиса systemd пропущено.")"
    return 0
  fi

  local unit_dir="${HOME}/.config/systemd/user"
  local unit_file="${unit_dir}/${SERVICE_NAME}"
  mkdir -p "$unit_dir"

  local mode_flag=""
  case "$MODE" in
    opentunnel) mode_flag=" --opentunnel" ;;
    funnel)     mode_flag=" --funnel" ;;
    cloudflare) mode_flag=" --cloudflare" ;;
    localhost)  mode_flag="" ;;
  esac

  cat > "$unit_file" <<EOF
[Unit]
Description=Remote Harness MCP Node (${MODE})
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=${INSTALL_DIR}/rhm-node --port ${PORT}${mode_flag}
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
EOF

  systemctl --user daemon-reload >/dev/null 2>&1 || true
  SERVICE_CREATED="$unit_file"
  ok "$(msg "Created systemd user service: ${unit_file}" "Создан пользовательский сервис systemd: ${unit_file}")"
}

# ---------------------------------------------------------------------------
# Optional Virtual HID Driver Setup (opt-in via --install-hid-driver)
# ---------------------------------------------------------------------------
setup_hid_driver() {
  [[ "$INSTALL_HID_DRIVER" -eq 1 ]] || return 0

  if [[ "$OS_TYPE" == "linux" && "$IS_TERMUX" -eq 0 ]]; then
    local helper=""
    if [[ -n "$SCRIPT_DIR" && -x "${SCRIPT_DIR}/scripts/install-linux-hid.sh" ]]; then
      helper="${SCRIPT_DIR}/scripts/install-linux-hid.sh"
    elif [[ -x "/usr/share/remote-harness-mcp/hid/install-linux-hid.sh" ]]; then
      helper="/usr/share/remote-harness-mcp/hid/install-linux-hid.sh"
    fi
    info "$(msg "Configuring optional Linux /dev/uinput virtual HID permissions (requires sudo)..." "Настройка опционального виртуального HID-ввода /dev/uinput на Linux (требуется sudo)...")"
    if [[ -n "$helper" ]]; then
      "$helper" --install --user "${USER:-}" || warn "$(msg "Failed to configure /dev/uinput permissions." "Не удалось настроить права /dev/uinput.")"
    else
      warn "$(msg "install-linux-hid.sh not found next to install.sh; configure /etc/udev/rules.d/99-rhm-uinput.rules manually." "Скрипт install-linux-hid.sh не найден рядом с install.sh; настройте /etc/udev/rules.d/99-rhm-uinput.rules вручную.")"
    fi
  elif [[ "$OS_TYPE" == "darwin" ]]; then
    if [[ -n "$SCRIPT_DIR" && -x "${SCRIPT_DIR}/scripts/install-macos-hid.sh" ]]; then
      info "$(msg "Configuring optional macOS virtual HID driver..." "Настройка опционального виртуального HID-драйвера macOS...")"
      "${SCRIPT_DIR}/scripts/install-macos-hid.sh" --install || warn "$(msg "macOS HID driver setup requires manual approval in System Settings." "Настройка HID-драйвера macOS требует подтверждения в Системных настройках.")"
    else
      warn "$(msg "Run scripts/install-macos-hid.sh --install to set up Karabiner VirtualHIDDevice on macOS." "Запустите scripts/install-macos-hid.sh --install для установки Karabiner VirtualHIDDevice на macOS.")"
    fi
  fi
}

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
print_summary() {
  local version_out=""
  if [[ -x "${INSTALL_DIR}/rhm" ]]; then
    version_out="$("${INSTALL_DIR}/rhm" --version 2>/dev/null || true)"
  fi
  if [[ -z "$version_out" ]]; then
    version_out="$(msg "unknown" "неизвестно")"
  fi

  printf '\n%s============================================================%s\n' "$C_CYAN" "$C_RESET"
  printf '%s%s%s\n' "$C_BOLD" "$(msg "Remote Harness MCP — Installation Complete" "Remote Harness MCP — Установка завершена")" "$C_RESET"
  printf '%s============================================================%s\n' "$C_CYAN" "$C_RESET"
  printf '  %-16s %s\n' "$(msg "Version:" "Версия:")" "$version_out"
  printf '  %-16s %s\n' "$(msg "Binary:" "Бинарник:")" "${INSTALL_DIR}/rhm-node"
  printf '  %-16s %s\n' "$(msg "Symlink:" "Симлинк:")" "${INSTALL_DIR}/rhm"
  if [[ -n "$INSTALLED_MACOS_APP" ]]; then
    printf '  %-16s %s\n' "$(msg "Desktop App:" "Приложение:")" "$INSTALLED_MACOS_APP"
  fi
  printf '  %-16s %s (%s %s)\n' "$(msg "Config:" "Конфигурация:")" "$MODE" "$(msg "port" "порт")" "$PORT"
  if [[ -n "$SERVICE_CREATED" ]]; then
    printf '  %-16s %s\n' "$(msg "Service:" "Сервис:")" "$SERVICE_CREATED"
  fi

  printf '\n%s%s%s\n' "$C_BOLD" "$(msg "Quickstart commands:" "Команды быстрого старта:")" "$C_RESET"
  printf '  rhm start --funnel\n'
  printf '  rhm start --cloudflare\n'
  printf '  rhm status\n'

  if [[ -n "$MACOS_LAUNCHD_PLIST" ]]; then
    printf '\n%s%s%s\n' "$C_BOLD" "$(msg "macOS LaunchAgent:" "Автозапуск macOS (LaunchAgent):")" "$C_RESET"
    printf '  launchctl print gui/%s/%s\n' "$(id -u)" "$MACOS_LAUNCHD_LABEL"
    printf '  launchctl bootout gui/%s %s\n' "$(id -u)" "$MACOS_LAUNCHD_PLIST"
  elif [[ -n "$SERVICE_CREATED" ]]; then
    printf '\n%s%s%s\n' "$C_BOLD" "$(msg "Systemd user service:" "Сервис systemd:")" "$C_RESET"
    printf '  systemctl --user enable --now %s\n' "$SERVICE_NAME"
    printf '  systemctl --user status %s\n' "$SERVICE_NAME"
  fi

  if [[ ":${PATH}:" != *":${INSTALL_DIR}:"* ]]; then
    printf '\n'
    warn "$(msg "${INSTALL_DIR} is not in your current shell PATH yet. Run: export PATH=\"${INSTALL_DIR}:\$PATH\"" "${INSTALL_DIR} ещё не добавлен в текущий PATH оболочки. Выполните: export PATH=\"${INSTALL_DIR}:\$PATH\"")"
  fi
  printf '\n'
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
main() {
  prescan_lang "$@"
  parse_args "$@"

  if [[ "$SHOW_HELP" -eq 1 ]]; then
    print_help
    exit 0
  fi

  validate_args
  detect_platform

  local env_tags="${OS_TYPE}/${ARCH_TYPE}"
  [[ "$IS_WSL" -eq 1 ]] && env_tags="${env_tags} (WSL)"
  [[ "$IS_TERMUX" -eq 1 ]] && env_tags="${env_tags} (Termux)"
  info "$(msg "Detected environment: ${env_tags}" "Определена среда: ${env_tags}")"

  if [[ "$UNINSTALL" -eq 1 ]]; then
    do_uninstall
    exit 0
  fi

  choose_mode

  local src_binary=""
  acquire_binary src_binary
  install_binary "$src_binary"
  install_macos_desktop_app
  ensure_path
  setup_service
  setup_hid_driver
  print_summary
}

if [[ "${RHM_INSTALL_SOURCE_ONLY:-0}" != "1" ]]; then
  main "$@"
fi
