# Remote Harness MCP (Rust)

[Русская версия (README_RU.md)](README_RU.md) · [Performance Benchmarks](docs/BENCHMARKS.md) · [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases) · [Security Policy](SECURITY.md)

> [!IMPORTANT]
> **Security note — advisory `GHSA-6j9r-p7q3-pvv7` / `MAL-2026-20962` (Dec 2, 2026) does NOT apply to this project.**
> That advisory affects **only** the deprecated legacy Python npm wrapper **`remote-harness-mcp`**
> (v0.4.5 / v0.5.1), which contained a hardcoded remote installer URL.
> `remote-harness-mcp-rs` is an **independent Rust rewrite**, is **not** published under that npm
> package, and contains **no hardcoded remote installers, relays, or VPS hosts**.
> See [SECURITY.md](SECURITY.md) for details and how to report vulnerabilities.

A fast, single-binary **Model Context Protocol (MCP)** server written in Rust for **Windows**, **Linux (`.deb` / WSL)**, **macOS**, and **Android (APK)**. Connect AI agents directly to your workstation, server, or phone over **Tailscale Funnel** or **Cloudflare Quick Tunnel** with built-in security policies, live audit logs, file sharing, and native desktop/device automation.

![Remote Harness MCP Desktop UI](docs/screenshots/desktop-en.png)

## Why Rust?

Compared to the original Python implementation (see full data in [docs/BENCHMARKS.md](docs/BENCHMARKS.md)):

- **3.4×–7.8× less idle RAM** on Windows (`10.6 MB` Working Set / `2.8 MB` Private Bytes vs `36.1 MB` / `21.8 MB`).
- **4.7× less CPU** on Windows and **3.6× less CPU** on Linux/WSL.
- **11.5× faster cold start** on Linux/WSL (`12.1 ms` vs `138.8 ms`).
- **3.8×–3.9× higher concurrent MCP throughput** (`2,342 RPS` on Windows, `1,974 RPS` on WSL vs `511–618 RPS` in Python).
- **11.6× faster `glob_find`**, **3.0× faster parallel `grep_search`**, and **6.6× faster `screen_capture`** on Windows.

## Key Features

- **Zero-config Remote Access:** Built-in `tsnet` **Tailscale Funnel** (with guided login, HTTPS/Funnel browser setup, and automatic Let's Encrypt TLS) and **Cloudflare Quick Tunnel** (`*.trycloudflare.com`).
- **32+ Native MCP Tools:**
  - **Filesystem & Search:** `read_file`, `write_file`, `edit_file`, `batch_read`, `batch_edit`, `list_dir`, `glob_find`, parallel `grep_search`, SQLite FTS5 `fs_index`, `win_places`.
  - **Shell & Background Jobs:** `bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill`, `git_status`, `git_diff`.
  - **Desktop & Media:** `screen_capture` (DXGI/X11/Android AccessibilityService), `desktop_input` (Windows UIA / X11), `read_media`.
  - **File Sharing:** Public tokenless links via `share_file` / `serve_dir` (`/share/<slug>/`), plus `share_gdrive` (OAuth 2.0 Device Flow).
  - **Node Control & Android:** `system_info`, `device_info`, `system_vitals`, `mesh_status`, `mesh_update`, `node_control`, `schedule`, plus Android `device_capture`, `device_control`, `device_messages`.
- **Security Controls:** Bearer token authentication, instant `read_only` mode, `pause`/`resume`, workspace isolation (`off` / `strict` / `with_network`), `.git` write protection, and real-time MCP audit logging.

### Interactive Console TUI (`rhm`)

![Remote Harness MCP Console TUI](docs/screenshots/cli-tui.png)

## Installation

### Linux (Debian / Ubuntu / WSL)

Download the latest `.deb` (`amd64` or `arm64`) from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases):

```bash
sudo dpkg -i ./rhm-node_0.1.0_amd64.deb
```

The package installs `/usr/bin/rhm-node`, the short `/usr/bin/rhm` symlink, and a user systemd unit (`/usr/lib/systemd/user/rhm-node.service`).

### Windows

Download the Windows installer or `rhm-node-windows-x86_64.zip` from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases). The desktop app (`rhm-desktop.exe`) runs in the system tray with a full WebView2 UI, QR codes, and live MCP logs.

### Android

Download `app-debug.apk` / signed APK from [Android APK Actions](https://github.com/LevRa7/remote-harness-mcp-rs/actions/workflows/android-apk.yml) or Releases. Enable **Remote Harness Screen Capture** in Android Accessibility settings for `screen_capture`.

## Quick Start

### Interactive Guided Launch (Linux / macOS / Windows CLI)

Simply run:

```bash
rhm
```

1. If no local node is running, `rhm` automatically starts an embedded node with **Tailscale Funnel**.
2. If you haven't signed in to Tailscale yet, the login link is printed to the console and opened in your browser.
3. If **HTTPS Certificates** or **Funnel** need to be enabled in your Tailscale admin console, `rhm` opens the exact settings page in your browser with step-by-step instructions and waits automatically.
4. Once online, `rhm` opens the interactive **main TUI menu** with your endpoint, status, and hotkeys.

### Headless / Service Mode

```bash
# Tailscale Funnel
rhm-node --funnel --workspace /path/to/project

# Cloudflare Quick Tunnel
rhm-node --cloudflare --workspace /path/to/project

# Or run as a systemd user service (after installing .deb)
systemctl --user enable --now rhm-node
```

## Building from Source

Requires Rust (stable) and Go (for embedded `tsnet` Tailscale Funnel):

```bash
cargo build --release -p rhm-node
# Optional: package .deb on Debian/Ubuntu
./scripts/build-deb.sh --binary target/release/rhm-node --out-dir dist
```

## Workspace Structure

- `crates/rhm-core` — MCP JSON-RPC 2.0 protocol, security policies, and all tool implementations.
- `crates/rhm-node` — Standalone `axum`/`tokio` HTTP/SSE server, CLI, and interactive TUI (`rhm`).
- `crates/rhm-desktop` — Native Windows tray & WebView2 desktop application.
- `crates/rhm-android` + `android/` — UniFFI bridge and Jetpack Compose Android app.
- `go/` — Embedded Tailscale `tsnet` Funnel helper (`tsfunnel.dll` / `libtsfunnel.so`).

## License

MIT — see [LICENSE](LICENSE).