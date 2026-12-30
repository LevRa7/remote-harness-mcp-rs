# Remote Harness MCP (Rust)

[![CI](https://github.com/LevRa7/remote-harness-mcp-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/LevRa7/remote-harness-mcp-rs/actions/workflows/ci.yml)

**v0.4.2** · **Rust** · **Windows / Linux / macOS / Android** · **MIT**  
[Русская версия (README_RU.md)](README_RU.md) · [Performance Benchmarks](docs/BENCHMARKS.md) · [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases) · [Security Policy](SECURITY.md)

A fast, single-binary **Model Context Protocol (MCP)** server written in Rust for **Windows**, **Linux (`.deb` / WSL)**, **macOS**, and **Android (APK)**. Connect AI agents directly to your workstation, server, or phone over **Tailscale Funnel** or **Cloudflare Quick Tunnel** with fail-closed authentication, workspace sandboxing, live audit logs, file sharing, and native desktop/device automation.

![Remote Harness MCP Desktop UI](docs/screenshots/desktop-en.png)

## Why Rust?

Compared to the original Python implementation (see full data in [docs/BENCHMARKS.md](docs/BENCHMARKS.md)):

- **3.4×–7.8× less idle RAM** on Windows (`10.6 MB` Working Set / `2.8 MB` Private Bytes vs `36.1 MB` / `21.8 MB`).
- **4.7× less CPU** on Windows and **3.6× less CPU** on Linux/WSL.
- **11.5× faster cold start** on Linux/WSL (`12.1 ms` vs `138.8 ms`).
- **3.8×–3.9× higher concurrent MCP throughput** (`2,342 RPS` on Windows, `1,974 RPS` on WSL vs `511–618 RPS` in Python).
- **11.6× faster `glob_find`**, **3.0× faster parallel `grep_search`**, and **6.6× faster `screen_capture`** on Windows.

## Architecture

```mermaid
flowchart LR
    Client["AI Client<br/>Gemini / ChatGPT / Claude<br/>(Streamable HTTP / SSE)"]
    Ingress["Opt-in Ingress<br/>Tailscale Funnel (embedded tsnet)<br/>or Cloudflare Quick Tunnel<br/>(Default: Loopback 127.0.0.1:18096)"]
    Node["rhm-node (Axum / Tokio)<br/>Bearer Auth · Optional 2FA · Rate Limit<br/>Policy Gate & Live Audit Log"]

    FS["Filesystem & Search<br/>Atomic I/O · ripgrep · SQLite FTS5"]
    Shell["Shell, Git & Jobs<br/>bash_exec · Async Jobs · Isolated git"]
    UI["Desktop & Device<br/>DXGI / UIA / X11 / Android"]
    Share["File Sharing<br/>Tokenless Links · Google Drive"]
    Orch["Orchestrator Mode<br/>CLI Harnesses & API Subagents"]

    Client -->|HTTPS + Bearer Token| Ingress
    Ingress -->|127.0.0.1| Node
    Node --> FS
    Node --> Shell
    Node --> UI
    Node --> Share
    Node --> Orch
```

## Key Features

- **Zero-Config Remote Access:** Local-first by default (`127.0.0.1:18096`), with opt-in embedded `tsnet` **Tailscale Funnel** (guided login, HTTPS/Funnel setup, automatic Let's Encrypt TLS) and **Cloudflare Quick Tunnel** (`*.trycloudflare.com`). Zero hardcoded relays or external VPS hosts.
- **32+ Native MCP Tools:**
  - **Filesystem & Search:** `read_file`, `write_file`, `edit_file`, `batch_read`, `batch_edit`, `list_dir`, `glob_find`, parallel `grep_search`, SQLite FTS5 `fs_index`, `win_places`.
  - **Shell & Background Jobs:** `bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill`, `git_status`, `git_diff`.
  - **Desktop & Media:** `screen_capture` (DXGI / X11 / Android AccessibilityService), `desktop_input` (Windows UIA / X11), `read_media`.
  - **File Sharing:** Public tokenless links via `share_file` / `serve_dir` (`/share/<slug>/`), plus `share_gdrive` (OAuth 2.0 Device Flow).
  - **Node Control & Android:** `system_info`, `device_info`, `system_vitals`, `mesh_status`, `mesh_update`, `node_control`, `schedule`, plus Android `device_capture`, `device_control`, `device_messages`.
  - **Orchestrator Mode:** Optional policy-enforced delegation to local AI coding CLI harnesses and OpenAI-compatible API endpoints (`orchestrator_config`, scoped write leases, worktree isolation).

### Interactive Console TUI (`rhm`)

![Remote Harness MCP Console TUI](docs/screenshots/cli-tui.png)

## Security & Production Hardening

Built for operators who want strict boundaries around AI tool execution (see full details in [SECURITY.md](SECURITY.md)):

- **Fail-Closed Auth & Optional 2FA:** Refuses to start without a bearer token unless `--no-auth` is explicitly passed; supports an optional salted second-factor password (`100,000` stretched SHA-256 rounds, `0o600` secret storage) and sliding-window rate limiting (`5` failures / `60s`).
- **Sensitive Path & `.git` Protection:** Blocks tool access to node credentials/state, `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, and `.git/hooks/*` / `.git/config` / `.git/worktrees/**` (with Windows NTFS ADS and symlink normalization).
- **Runtime Guardrails:** Instant `read_only` mode, `pause`/`resume`, workspace sandboxing (`off` / `strict` / `with_network`), isolated `git` subprocesses (`--literal-pathspecs`, `GIT_CEILING_DIRECTORIES`), and real-time MCP audit logging.
- **Verified CI & Supply Chain:** Tested on Linux, Windows, and macOS (`cargo fmt`, `cargo clippy -D warnings`, `cargo test`, `go test`) with automated `cargo audit` checks and `SHA256SUMS` on GitHub Releases.

## Installation

### Linux (Debian / Ubuntu / WSL)

Download the latest `.deb` (`amd64` or `arm64`) from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases):

```bash
sudo dpkg -i ./rhm-node_0.4.2_amd64.deb
```

Installs `/usr/bin/rhm-node`, the `/usr/bin/rhm` symlink, and a user systemd unit (`/usr/lib/systemd/user/rhm-node.service`).

### Windows

Download the Windows installer or `rhm-node-windows-x86_64.zip` from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases). The desktop app (`rhm-desktop.exe`) runs in the system tray with a native WebView2 UI, QR pairing, and live MCP logs.

### macOS

Download the macOS installer/archive from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases) or build from source with `cargo build --release -p rhm-node`.

### Android

Download the APK from [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases) or [Android APK Actions](https://github.com/LevRa7/remote-harness-mcp-rs/actions/workflows/android-apk.yml). Enable **Remote Harness Screen Capture** in Android Accessibility settings for `screen_capture`.

## Quick Start

### Interactive Guided Launch (Linux / macOS / Windows CLI)

```bash
rhm
```

1. Starts an embedded node with **Tailscale Funnel** if no local node is running.
2. Opens the Tailscale login URL automatically if you are not signed in.
3. Guides you through enabling **HTTPS Certificates** and **Funnel** in your Tailscale admin console if needed.
4. Launches the interactive **TUI menu** with your endpoint URL, status, and hotkeys.

### Headless / Service Mode

```bash
# Tailscale Funnel
rhm-node --funnel --workspace /path/to/project

# Cloudflare Quick Tunnel
rhm-node --cloudflare --workspace /path/to/project

# Run as a systemd user service (after installing .deb)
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

- `crates/rhm-core` — MCP JSON-RPC 2.0 protocol, security policies, orchestrator, and all tool implementations.
- `crates/rhm-node` — Standalone `axum`/`tokio` HTTP/SSE server, CLI, and interactive TUI (`rhm`).
- `crates/rhm-desktop` — Native Windows tray & WebView2 desktop application.
- `crates/rhm-installer` — Native GUI installer for Windows.
- `crates/rhm-android` + `android/` — UniFFI bridge and Jetpack Compose Android app.
- `go/` — Embedded Tailscale `tsnet` Funnel helper (`tsfunnel.dll` / `libtsfunnel.so`).

## License

MIT — see `Cargo.toml`.
