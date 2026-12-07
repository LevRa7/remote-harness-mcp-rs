# Changelog

All notable changes to `remote-harness-mcp-rs` are documented in this file.

## [Unreleased]

## [0.4.1] — 2026-12-08 — Scoped Write-Leases, Activity-Based Idle Timeouts, MCP-Style Subagent Logs & DSH Fix
- **Scoped Write-Lease Enforcement (`crates/rhm-core/src/orchestrator/leases.rs`, `tools.rs`, `config.rs`)**: added `enforcement_mode` (`lease` | `advisory`, default `lease` ON) and the `orchestrator_lease` MCP tool so direct file/shell mutations require an active scoped lease, with a binary **"Strict enforcement" / "Принудительный режим"** toggle + `?` tooltip in Desktop & Web UI and `orchestrator_config` MCP support.
- **Activity-Based Idle Timeout (`crates/rhm-core/src/orchestrator/runner_cli.rs`, `config.rs`)**: switched default wall-clock `default_timeout_sec` to `0` (unlimited) and introduced `idle_timeout_sec` (default `180`s) driven by monotonic stdout/stderr activity so long-running subagents no longer time out while actively working.
- **MCP-Style Subagent Action Logs & Scroll Pinning (`runner_cli.rs`, `runs.rs`, `crates/rhm-desktop/src/ui/index.html`, `crates/rhm-node/src/landing.rs`)**: extracted `tool_info.parameters`, `output`/`error`, and `duration_seconds` from `agy` (and unified `ClaudeCode`, `OpenCode`, `Omp`, `Dsh`), collapsed paired `RUN` → `TOOL`/`ERR` updates into single expandable `.log-line` rows with copy buttons, and preserved/pinned scroll position across rerenders.
- **DSH CLI Flag Ordering & Security/Perf Hardening (`runner_cli.rs`, `fs_tools.rs`, `server.rs`)**: moved `--json` after `--patch` so `dsh` launches cleanly without `unknown option '--patch'`, enforced `dsh` read-only mode, eliminated `read_file` line duplication, capped log redaction at 16 KB, offloaded 2FA hashing, and normalized CRLF in `claude_plugin.rs` for Windows CI.

## [0.4.0] — 2026-12-07 — Isolated Worktrees, Harness Manifests, Agent State & Hosted Claude Plugin
- **Isolated Git Worktree Engine (`crates/rhm-core/src/orchestrator/worktree.rs`)**: added per-agent worktrees with Windows long-path support, orphan pruning, and a non-Windows warning cleanup.
- **Declarative Harness Manifests & Config Provenance (`crates/rhm-core/src/orchestrator/manifests.rs`, `config.rs`)**: added TOML harness manifests and provenance tracking for resolved configuration.
- **Agent State & Async Wait (`crates/rhm-core/src/orchestrator/mod.rs`, `runs.rs`, `crates/rhm-core/src/tools.rs`)**: added blocked-state classification, worktree dispatch, and async `wait_ms`.
- **Desktop & Web Orchestrator Controls (`crates/rhm-core/ui/orchestrator.html`, `crates/rhm-desktop/src/ui/index.html`, `crates/rhm-node/src/landing.rs`)**: added `agent_state` badges, worktree diff/cleanup controls, and manifest reload.
- **DSH Headless Provider & Streaming (`crates/rhm-core/src/orchestrator/runner_cli.rs`, `crates/rhm-desktop/src/desktop_app.rs`)**: inherited provider env and credential references, streamed `dsh --json` without a sandbox, and added a single-instance desktop lock.
- **macOS & Updater Fixes (`crates/rhm-core/src/updater.rs`, `install.sh`, `crates/rhm-desktop/src/desktop_app.rs`)**: fixed double launch on login and added an hourly online update check.
- **Hosted Claude Plugin (`claude-plugin/`, `.claude-plugin/marketplace.json`)**: added the hosted plugin manifest, Rust orchestrator skill, and layout tests.
- **Security Documentation (`SECURITY.md`)**: documented the security policy, clarified the legacy npm advisory, and removed the README advisory banner.

## [0.3.4] — 2026-12-04 — Detailed Live Subagent Actions & Auto-Scroll to Latest Entry
- **Detailed Subagent Stream Formatting (`crates/rhm-desktop/src/ui/index.html`, `crates/rhm-node/src/landing.rs`, `crates/rhm-core/ui/shared.css`)**: parses structured tool args, results, status markers (`▸` / `✓` / `✕`), thoughts, and assistant text across both Desktop and Web monitors.
- **Auto-Scroll to Latest Entry**: keeps `.run-output` scrolled to the bottom (`scrollTop = scrollHeight`) as new output arrives or during active runs instead of resetting to the top.

## [0.3.3] — 2026-12-04 — Use `/mcp` Streamable HTTP Endpoint for Gemini Connect & Landing Hints
- **Updated Gemini Connect & Landing URLs (`crates/rhm-core/ui/connect_modal.html`, `crates/rhm-core/ui/shared_ui.js`, `crates/rhm-desktop/src/ui/index.html`, `crates/rhm-node/src/landing.rs`)**: switched Gemini connection URLs and RU/EN onboarding hints from `/sse` to Streamable HTTP (`/mcp`) while keeping `/sse` available for legacy-transport clients.

## [0.3.2] — 2026-12-04 — Telegram-Style Shared Update Bar (Desktop & Web), Live Progress & Windows Release Asset Fix
- **Added Shared Telegram-Style Bottom Update Bar (`crates/rhm-core/ui/update_bar.html`, `shared.css`, `shared_ui.js`, `crates/rhm-core/src/ui.rs`)**: identical blue bottom banner across Desktop and Web UI showing available updates, live chunked download progress (% and MB bar), SHA256 verification, and a **"Запустить новую версию" / "Launch new version"** button on completion (no forced auto-install).
- **Extended Self-Updater State Machine (`crates/rhm-core/src/updater.rs`)**: added process-wide `UpdateStatusSnapshot`, background check-only polling, streaming download progress callbacks, pre-swap executable path capture + `.bak.<pid>` fallback on Windows, startup stale `.bak` cleanup, and optional `MESH_UPDATE_API_BASE` override.
- **Wired Desktop & Web Update Controls (`crates/rhm-desktop`, `crates/rhm-node`)**: exposed `update` state in `GET /api/web/state`, added `start_update` / `restart_to_update` / `check_update` actions in both Web (`/api/web/control`) and Desktop IPC, adaptive 350ms Web progress polling + auto-reload on restart, and clean `shutdown_blocking()` + relaunch in `rhm-desktop`.
- **Fixed Windows Release Asset Naming (`scripts/build-win-installer.ps1`, `.github/workflows/release.yml`)**: staged architecture-scoped `rhm-desktop-windows-{x86_64,x86,aarch64}.exe` and `rhm-node-windows-{x86_64,x86,aarch64}.exe` binaries into `SHA256SUMS` and eliminated cross-arch loose `.exe` collisions during `merge-multiple`.

## [0.3.1] — 2026-12-04 — DSH Multi-Provider Catalog Discovery, Visible-Only Select All & MCP Connect Help
- **Fixed DSH Provider & Model Discovery (`crates/rhm-core/src/orchestrator/discovery.rs`, `runner_cli.rs`)**: added `locate_dsh_electron_asar` (including macOS `Contents/MacOS/DeepSeek Harness` + `Contents/Resources/app.asar` bundle layout) to query the bundled `@earendil-works/pi-ai` provider catalog via `ELECTRON_RUN_AS_NODE=1` across all `~/.dsh/profiles/*` profiles, detecting newly enabled providers such as `opencode-go` during `scan`.
- **Fixed Filtered Model Selection (`crates/rhm-desktop`, `crates/rhm-node`)**: `Select All` now selects strictly the currently visible models matching active provider toggles and search filter (`new Set(visible)` with empty-filter guard).
- **Added MCP Endpoint `?` Help Button & Shared Connect Modal (`crates/rhm-core/ui`, `crates/rhm-desktop`, `crates/rhm-node`)**: extracted `#connectModal` into shared `connect_modal.html` / `shared_ui.js` and added a circular `?` button next to `Copy` in `MCP Endpoint` opening the client setup popup in both Desktop and Web UI.
- **Verified**: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` (434 passed, 0 failed).

## [0.3.0] — 2026-12-04 — Full macOS Support, Desktop GUI/Tray, Native Tools & Universal DMG Installer
- **Added macOS Desktop GUI & Menu Bar Tray (`crates/rhm-desktop`)**: enabled `tao` + `wry` (`WKWebView`) + `tray-icon` (`NSStatusBar`) + `rfd` native folder picker + `arboard` clipboard + `open` browser links + Dock reopen (`Event::Reopen`) + close-to-tray persistence.
- **Ported MCP Tools to macOS (`crates/rhm-core`)**:
  - `screen_capture` (`media.rs`): macOS capture via `/usr/sbin/screencapture` with timeout, RAII temp cleanup, and Screen Recording permission guidance.
  - `desktop_input` (`desktop_input.rs`, `policy.rs`): native `CoreGraphics` (`CGEvent`) + `ApplicationServices` (`AXUIElement`) backend for `get_cursor`, `move`, `click`, `drag`, `scroll`, Unicode `type_text`, `key_press`, and `get_tree` (`macos-ax`), plus cross-platform `allow_desktop_input` default.
  - `device_info` (`device_info.rs`): macOS battery (`pmset -g batt`), thermal/sensors (`pmset -g therm` / `sysctl`), and `laptop`/`desktop` detection.
  - `win_places` (`win_places.rs`) & `orchestrator/discovery.rs`: APFS system mount filtering, Spotlight `recent_files`, and macOS Homebrew/user bin discovery paths.
- **Added macOS Packaging, Autostart & Release CI**:
  - `scripts/build-macos-dmg.sh` & `assets/icons/rhm-installer.icns`: builds `RemoteHarnessMCP.app`, `Install Remote Harness MCP.app`, `.VolumeIcon.icns`, universal `.dmg`, and `rhm-node-macos-*` binaries.
  - `install.sh`: installs `.app`, CLI symlinks (`rhm`, `rhm-node`, `rhm-desktop`), `zsh` `PATH`, and `LaunchAgent` autostart (`launchctl bootstrap`).
  - Wired `build-macos` into `.github/workflows/release.yml` and fixed `.github/workflows/macos-installer.yml`.
- **Verified**: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), `cargo test --workspace` (433 passed), and green GitHub Actions across `CI`, `macOS Installer`, `Linux DEB`, `Windows Installer`, and `Android APK`.

### 2026-12-02 — Windows Desktop GUI + Tray, Windows Installer, Self-Updater & Audited Termux Tools (296 Win / 223 Linux tests)
- **Added** `crates/rhm-desktop` (native Material 3 Dark Teal GUI & Windows System Tray app matching Android `Theme.kt`/`RhmApp.kt`/`QrCodeDialog.kt`): replaces the TUI with full live controls (`Status`, `Usage today`, `Tailscale Funnel`/`Cloudflare`/`Localhost`, `Read-only`/`Full access`, `Workspace` folder picker, `Isolation: OFF/Strict/With network`, `Remote control`, `MCP endpoint` + `Token` + `QR code`, live logs) and dynamic Windows tray icon/menu, wired to live `NodeHandle` methods in `crates/rhm-node/src/server.rs`.
- **Added** `crates/rhm-installer` & `scripts/build-win-installer.ps1` (native Material 3 Dark Teal 4-step Windows GUI installer & uninstaller): User PATH, Start Menu/Desktop shortcuts, Tray autostart (`HKCU\...\Run`), Windows Add/Remove Programs registration, and `--silent`/`--uninstall` CLI modes.
- **Added** Phase 5.2b self-updater (`crates/rhm-core/src/updater.rs` — `mesh_update` MCP tool with fail-closed `SHA256SUMS` verification and atomic `.bak` swap/rollback) and `.github/workflows/release.yml` (cross-platform release binaries + `SHA256SUMS`).
- **Integrated** audited Android/Termux modules (`termux_api.rs`, `device_info.rs`, `device_actions.rs`) with all 9 High/Medium Native Verifier findings resolved and Phase 6 `DeviceBridge` precedence preserved in `tools.rs`.
- **Verified locally (`scripts/check-local.ps1`)**: `cargo fmt --check` clean, `cargo clippy --workspace --all-targets -- -D warnings` = **0 warnings** across all 5 crates, **296/296 tests PASS on Windows 11** (`rhm-core`: 221, `rhm-desktop`: 13, `rhm-installer`: 17, `rhm-node`: 45), and **223/223 `rhm-core` tests PASS live on WSL2 `Debian13Store`** under `Xvfb` + `openbox`.

### 2026-12-02 — Phase 3.4b Wave 3 Audit Fixes & Full Cross-Platform Verification (193 Win / 151 Linux tests)
- **Fixed** all 5 Wave 3 Native Verifier findings:
  - `crates/rhm-node/src/main.rs`: always stamps `_origin="mcp"` on remote tool calls, hardens `ensure_session` against session fixation with 256-session cap / 30m idle TTL / generation guard, and forwards pre-formed `read_media` MCP `image` blocks intact.
  - `crates/rhm-core/src/desktop_input.rs`: restricts Linux X11 `KeyboardMap::lookup` to Group 1 (columns 0..2) and uses `lookup_char` in `key_press` (verified with 2 new Linux unit tests).
  - `crates/rhm-node/src/setup.rs`: YAML-quotes `credentials-file`, enforces strict DNS `normalize_hostname`, and requires a real subdomain for `trycloudflare.com`.
- **Fixed** cross-platform build & test stability: set `default-features = false` on `reqwest` in `Cargo.toml` (eliminating `openssl-sys` on Linux/WSL2) and added clean `Shutdown::Write` half-close in `crates/rhm-core/src/shares.rs` (eliminating Windows Winsock `ConnectionReset` 10054 race).
- **Verified**: `cargo fmt --all -- --check` clean, `cargo clippy --workspace --all-targets -- -D warnings` = **0 warnings**, **193/193 tests PASS on Windows 11** (`149` `rhm-core` + `44` `rhm-node`), and **151/151 `rhm-core` tests PASS live on WSL2 `Debian13Store`** under `Xvfb :99` + `openbox` + `xterm`.

### 2026-12-02 — Wave 4 Complete: Shares/GDrive, Wave 2 Audit Fixes & Wave 3 Native Audit (149 tests, 30 tools)
- **Completed** Phase 2.3b Wave 2 audit fixes: wired `glob_find` `use_index="auto"|"only"|"off"` to `fs_index::query_index` (including v0.7.6 `stale: true`), expanded `batch_read` allowlist to Wave 2 read-only tools + `fs_index(status)`, synced `policy_lock`/`paused`/`_origin="mcp"` default in `node_tools.rs` & `tools.rs`, capped `ScheduleStore`, and removed redundant FTS5 rebuilds in `fs_index.rs`.
- **Ported & wired** `crates/rhm-core/src/shares.rs` (`share_file`, `serve_dir`, `share_list`, `unshare`, `share_gdrive` with pure-Rust `reqwest` + `zip` chunking and v0.7.6 immediate `not_authenticated` on `cleanup`/`logout`; OAuth client credentials loaded via env/`gdrive_client.json`, never hardcoded) — `rhm-core` now registers **30 MCP tools**.
- **Verified** `cargo test -p rhm-core` (**149 passed**, 0 failed) and `cargo clippy -p rhm-core --all-targets -- -D warnings` (0 warnings).
- **Completed** Wave 3 Native Verifier audit (`NEEDS_FIX`): `media.rs` passed; logged 3 high-severity fixes in `rhm-node/src/main.rs` (`_origin="mcp"` stamping, `state.sessions` TTL/cap & session fixation, forwarding `read_media` MCP `image` blocks) + 2 medium fixes (`desktop_input.rs` Linux X11 Group 2+ keymap lookup, `setup.rs` YAML quoting & `trycloudflare.com` subdomain check).

### 2026-12-02 — Wave 3 Complete + Live WSL2 (Xvfb + Openbox) X11 Verification (136 tests on Win & Linux)
- **Ported & wired** cross-platform Computer Use & Media into `rhm-core` (**25 MCP tools total**):
  - `desktop_input.rs`: native Win32 `SendInput`/`SetCursorPos` + COM `IUIAutomation` `get_tree` on Windows, AND pure-Rust X11 `x11rb` + `XTEST` + window tree `get_tree` on Linux (zero C deps).
  - `media.rs`: native Win32 GDI `BitBlt` (Windows) and X11 `get_image` (Linux) `screen_capture` (in-memory PNG/JPEG resize + v0.7.6 `elapsed_ms`) + `read_media`.
- **Upgraded** `crates/rhm-node/src/main.rs` (Streamable HTTP + SSE, live `Arc<Mutex<NodePolicy>>`, `--token`/`--no-auth`, v0.7.6 `job_output` `isError` rule) and added `crates/rhm-node/src/setup.rs` (Cloudflare Tunnel no-auth, release/SHA256SUMS checker).
- **Verified on Windows 11**: **136/136 `rhm-core` tests pass**, `cargo clippy -p rhm-core --all-targets -- -D warnings` = **0 warnings**.
- **Verified live on WSL2 (`Debian13Store`) with `Xvfb :99` + `openbox` WM + `xterm`** (`scripts/test-wsl-wm.sh`): **136/136 `rhm-core` tests pass on Linux** (including live X11 `desktop_input` + `screen_capture`); caught and fixed an async X11 `flush` vs `sync` race in `move_pointer`.
- **Completed** Wave 2 Native Verifier audit (`NEEDS_FIX`): confirmed all Phase 1.2c fixes passed; logged 3 blockers (`glob_find` `use_index` wiring, `batch_read` Wave 2 allowlist, `NODE_STATE` vs `policy_lock` + `paused` enforcement) for Phase 2.3b.

### 2026-12-02 — Parallel Wave 2 Complete: Search, FTS5 Index, Node Tools, Win Places & v0.7.6 Parity (115 tests)
- **Completed** Phase 1.2c fixes: process-tree kill on timeout/`job_kill` (`shell_tools.rs`), bounded capture + 20s timeout + `core.hooksPath=NUL` (`git_tools.rs`), `job_output` stderr pagination, and v0.7.6 `batch_read` allowlist (`git_status`, `git_diff`, `job_list`, `job_output` with `wait_ms=0`).
- **Ported & wired** 4 new modules into `rhm-core` (22 MCP tools total):
  - `fs_search.rs` (`glob_find`, `grep_search` on `ignore` + `globset` + `grep-regex` + `grep-searcher`).
  - `fs_index.rs` (bundled SQLite FTS5 via `rusqlite`, v0.7.6 auto-prune of deleted roots, `stale: true`, `MESH_FS_INDEX_DB`).
  - `node_tools.rs` (`node_control` with standalone `online: true` & dynamic `cd`, `mesh_status`, `system_info`, `system_vitals` via `sysinfo`, `schedule`).
  - `win_places.rs` (v0.7.6 `$*` filter, non-empty drives, XDG + WSL2 `/mnt/[a-z]`).
- **Verified** `cargo fmt --all`, `cargo test --workspace` (**115 passed**, 0 failed: 112 in `rhm-core`, 3 in `rhm-node`), and `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings).

### 2026-12-02 — Phase 1.1b Fixes, Phase 1.2 Integration & Native Audit (71 tests)
- **Fixed** all 4 Phase 1.1 Native Verifier findings via DSH (`deepseek-v4.1-flash`, `high`): MCP `CallToolResult` envelope with `isError` in `rhm-node`, consecutive `..` handling in `normalize_lexically`, Windows case-insensitive `write_roots` + verbatim prefix normalization, and optional `mode` parameter on `write_file`.
- **Wired** `shell_tools.rs` (`bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill`) and `git_tools.rs` (`git_status`, `git_diff`) into `rhm-core/src/tools.rs` and removed `crates/rhm-gateway` from the workspace (`ea3db49`).
- **Verified** `cargo test --workspace` (**71 passed**, 0 failed: 68 in `rhm-core`, 3 in `rhm-node`) and `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings).
- **Completed** Phase 1.2 Native Verifier audit (`NEEDS_FIX`): logged blocking fixes for process-tree termination on timeout/`job_kill` (`shell_tools.rs`) and bounded capture + timeout (`git_tools.rs`), plus `job_output` stderr pagination and `core.hooksPath=NUL`/`/dev/null`.

### 2026-12-02 — Scope Update & Phase 1.1 Native Audit
- **Updated** `docs/PORT_PLAN.md` and `./TASKS.md` to drop the VPS bridge/gateway (`rhm-gateway`) and WebSocket tunnel mode; the Rust port now targets standalone `rhm-node` exposed exclusively via **Tailscale Funnel** or **Cloudflare Tunnel (no auth)**.
- **Completed** Phase 1.1 implementation (`policy.rs`, `fs_tools.rs`, `tools.rs`, `rhm-node` CLI `--write-root`), replaced temporary `vendor/sha2` with crates.io `sha2 = "0.10.9"` (32/32 tests pass, 0 clippy warnings).
- **Completed** Phase 1.1 Native Verifier audit (`NEEDS_FIX`): logged 4 concrete fixes (MCP `tools/call` response envelope, `normalize_lexically` consecutive `..` bug, Windows `write_roots` case-insensitivity/normalization, and optional `mode` param on `write_file`).
- **Started** parallel Phase 1.2a (`shell_tools.rs`, `reasoning=high`) and Phase 1.2b (`git_tools.rs`, `reasoning=low`) DSH subagents.

### 2026-12-01 — Phase 0: Environment, Workspace Scaffold & Orchestration Setup
- **Created** public repository [`LevRa7/remote-harness-mcp-rs`](https://github.com/LevRa7/remote-harness-mcp-rs) and local port directory `D:\MyProjects\remote-harness-mcp-rs` (commit `38ed9d8`).
- **Initialized** Cargo workspace (`rhm-core`, `rhm-node`, `rhm-gateway`), CI workflow, `scripts/run-dsh.ps1` (`opencode-go` / `deepseek-v4.1-flash`), `docs/PORT_PLAN.md`, `./TASKS.md`, and `./CHANGELOG.md` (commit `a57bf08`).
- **Installed** Rust (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) and Visual Studio Build Tools 2022 (`17.14.45`) on Matebook-Win.
