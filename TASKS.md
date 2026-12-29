# Port Tasks & Status

## Scope Note
- **Excluded**: VPS bridge/gateway (`rhm-gateway`, `gateway.py`) and WebSocket tunnel agent (`core/agent.py`).
- **Included exposure modes**: **Tailscale Funnel** and **Cloudflare Tunnel (no auth)** only.

## Phase 0 — Environment & Scaffold
- [x] Create GitHub repo `LevRa7/remote-harness-mcp-rs` and local folder `D:\MyProjects\remote-harness-mcp-rs`
- [x] Install Rust (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) and Visual Studio Build Tools 2022
- [x] Verify baseline `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`
- [x] Configure DeepSeek Harness runner (`scripts/run-dsh.ps1`) with `opencode-go` / `deepseek-v4.1-flash`
- [x] Initialize `docs/PORT_PLAN.md`, `./TASKS.md`, and `./CHANGELOG.md`

## Phase 1 — Core Filesystem, Batch, Shell & Git Tools (`rhm-core`)
- [x] **1.1 Filesystem & Batch Tools** (`dsh:deepseek-v4.1-flash`, `high`): implemented `write_file`, `edit_file`, `batch_read`, `batch_edit`, `NodePolicy` guards (32/32 tests pass, 0 clippy warnings)
- [x] **1.1 Native Verification** (`native-verifier`): verdict `NEEDS_FIX` — found 4 parity/correctness bugs (MCP `tools/call` envelope, `normalize_lexically` consecutive `..`, Windows `write_roots` casing/normalization, `write_file` `mode` param)
- [x] **1.1b Fix Native Verifier Findings** (`dsh:deepseek-v4.1-flash`, `high`): all 4 findings fixed (MCP `CallToolResult` envelope + `isError`, `normalize_lexically` `..`, Windows `write_roots` case-insensitivity, `write_file` `mode`); **71/71 tests pass, 0 clippy warnings**
- [x] **1.2a Shell & Job Tools** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/shell_tools.rs` wired into `tools.rs`
- [x] **1.2b Read-Only Git Tools** (`dsh:deepseek-v4.1-flash`, `low`): `crates/rhm-core/src/git_tools.rs` wired into `tools.rs`; `crates/rhm-gateway` removed
- [x] **1.2 Native Verification** (`native-verifier`): verdict `NEEDS_FIX` — 2 blocking issues (process-tree kill in `shell_tools.rs`, bounded output + timeout in `git_tools.rs`) + 2 medium items (`job_output` stderr pagination, `core.hooksPath=NUL`)
- [x] **1.2c Fix Phase 1.2 Native Verifier Findings + v0.7.6 `batch_read` Parity** (`dsh:deepseek-v4.1-flash`, `high`): process-tree kill (`shell_tools.rs`), bounded capture + timeout (`git_tools.rs`), `job_output` stderr pagination, `core.hooksPath=NUL`, and `git_status`/`git_diff`/`job_list`/`job_output` in `batch_read`

## Phase 2 — High-Speed Search & FTS5 Index (`rhm-core`)
- [x] **2.1 Parallel Search** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/fs_search.rs` (`glob_find` & `grep_search` via `ignore` + `globset` + `grep-regex` + `grep-searcher`)
- [x] **2.2 SQLite FTS5 Index** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/fs_index.rs` (`rusqlite` bundled + v0.7.6 auto-prune, `stale: true`, `MESH_FS_INDEX_DB`)
- [x] **2.3 Wave 2 Native Verification** (`native-verifier`): verdict `NEEDS_FIX` — 1.2c fixes PASSED; 3 blockers logged (`glob_find` `use_index` wiring, `batch_read` Wave 2 allowlist, `NODE_STATE` vs `policy_lock` + `paused` enforcement)
- [x] **2.3b Fix Wave 2 Native Verifier Findings** (`dsh:deepseek-v4.1-flash`, `high`): `glob_find` `use_index` wiring, `batch_read` Wave 2 allowlist, `NODE_STATE`/`policy_lock` + `paused` + `_origin`, SQLite FTS5 polish

## Phase 3 — Standalone HTTP/SSE MCP Server, Shares & Node Utilities (`rhm-node`)
- [x] **3.1 Streamable HTTP + SSE Transport, Live `Mutex<NodePolicy>` & v0.7.6 Auto-Profile** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-node/src/main.rs` written (pending Go/gcc in parallel `tsnet` `build.rs` to run `rhm-node` tests)
- [x] **3.2 Node Control, System Info/Vitals & Schedule** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/node_tools.rs` (v0.7.6 standalone `online: true`, dynamic `cd` workspace sync, POSIX disk & Linux TUN telemetry)
- [x] **3.3 `share_file`, `serve_dir`, `share_list`, `unshare`, `share_gdrive`** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/shares.rs` wired into `rhm-core` (**30 MCP tools, 149/149 `rhm-core` tests pass, 0 clippy warnings**)
- [x] **3.4 Wave 3 Native Verification** (`native-verifier`): verdict `NEEDS_FIX` — 3 high-severity findings in `rhm-node/src/main.rs` (`_origin="mcp"` stamping, `state.sessions` TTL/cap & fixation, `read_media` image block forwarding) + 2 medium (`desktop_input.rs` X11 Group 2+ keymap, `setup.rs` YAML quoting/hostname)
- [x] **3.4b Fix Wave 3 Native Verifier Findings** (`dsh:deepseek-v4.1-flash`, `high`): all 5 findings fixed (`_origin="mcp"`, session TTL/cap/fixation/generation guard, `read_media` image block forwarding, Linux X11 Group 1 keymap, YAML quoting & `trycloudflare.com` subdomain), plus `reqwest` `default-features = false` (zero `openssl-sys` on Linux) and clean TCP `Shutdown::Write` in `shares.rs`; **193/193 tests PASS on Windows** (`149` `rhm-core` + `44` `rhm-node`), **151/151 `rhm-core` tests PASS on WSL2 Linux (`Xvfb` + `openbox`)**, 0 clippy warnings, `cargo fmt --check` clean

## Phase 4 — Cross-Platform Computer Use (Windows + Linux X11) & Media (`rhm-core`)
- [x] **4.1 Cross-Platform `desktop_input`** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/desktop_input.rs` — Windows Win32 `SendInput` + COM `IUIAutomation` `get_tree`, AND Linux pure-Rust X11 `x11rb` XTEST + X11 window tree `get_tree`
- [x] **4.2a `win_places`** (`dsh:deepseek-v4.1-flash`, `low`): `crates/rhm-core/src/win_places.rs` (v0.7.6 `$*` filter, non-empty drives, XDG + WSL2 `/mnt/[a-z]`)
- [x] **4.2b Cross-Platform `screen_capture` (Windows GDI + Linux X11) + `read_media`** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/media.rs` (v0.7.6 `elapsed_ms`, JPEG/PNG resize via `image`); **136/136 `rhm-core` tests pass on Windows, 0 clippy warnings**
- [x] **4.3 WSL2 (`Debian13Store`) + Xvfb + Openbox Live WM Integration Test** (`scripts/test-wsl-wm.sh`): **136/136 `rhm-core` tests PASS on Linux** (live X11 `desktop_input` `get_cursor`/`move`/`get_tree` + live X11 `screen_capture` under `openbox` + `xterm`; caught and fixed X11 `conn.sync()` race!)

## Phase 5 — Tailscale Funnel (tsnet/CGO) & Cloudflare Tunnel, CI, Termux & Self-Updater
- [x] **5.1 In-Process Tailscale Funnel (tsnet + CGO) & Cloudflare Quick Tunnel** (`821834d`, parallel team): Userspace networking proxy via `tsnet` CGO embed + `cloudflare-quick-tunnel` (44 `rhm-node` tests)
- [x] **5.2a Fix GitHub CI & Thorough Local Pre-Push Verification** (`eb74274`, `a0390d3`): Fixed `.github/workflows/ci.yml` (`setup-go`, CGO/MinGW/macOS linker, `xvfb` on Ubuntu) + `scripts/check-local.ps1` & `.git/hooks/pre-push`
- [x] **5.2b Single-Binary Self-Updater & Cross-Platform Release CI** (`21d4f66`, `dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/updater.rs` (`mesh_update`: `status`/`check`/`apply`, fail-closed `SHA256SUMS`, atomic `.bak` swap + rollback) + `.github/workflows/release.yml`
- [x] **5.4 Android / Termux Port, Audit & Live ADB Testing** (`05b9d8f`, `51eb849`, `8db4437`, `c02fc93`): `termux_api.rs`, `device_info.rs`, `device_actions.rs` ported via DSH, audited by native verifier (all 9 High/Medium findings resolved), integrated with Phase 6 `DeviceBridge` priority, verified live on `PHY110` (`228/228` native Termux tests + live E2E)
- [ ] **5.3 Final End-to-End Native Verification**

## Phase 7 — Windows Desktop GUI, System Tray & Installer (Material 3 Dark Teal, Matching Android)
- [x] **7.1 Windows Desktop Settings GUI & System Tray (`crates/rhm-desktop`)** (`519c1bf`, native designer): `tao` + `wry` WebView2 + `tray-icon` app matching Android `Theme.kt`/`RhmApp.kt`/`QrCodeDialog.kt`, replacing TUI with all original settings (Status, Usage, Tailscale Funnel/Cloudflare, Read-only/Full access, Workspace picker, Isolation, Remote control, MCP endpoint/token/QR, live logs) + Windows System Tray menu (13 tests)
- [x] **7.2 Windows GUI Installer & Uninstaller (`crates/rhm-installer`)** (`7fb044f`, native designer): 4-step Material 3 wizard (`Welcome` → `Options` → `Installing` → `Ready`), User PATH + shortcuts + Tray autostart + Windows Add/Remove Programs uninstaller, silent CLI mode, and `scripts/build-win-installer.ps1` (17 tests)

## Phase 6 — Native Android APK (Kotlin/Compose + Rust UniFFI, Replacing Termux)
- [x] **6.1a Reusable `rhm-node` Library API (`server.rs`)** (`dsh:deepseek-v4.1-flash`, `high`): verified externally — `cargo fmt`, `cargo clippy -p rhm-node --all-targets -- -D warnings` (0 warnings), `cargo test -p rhm-node` (45/45 pass, incl. `start_node` live HTTP + `set_read_only` + `shutdown` test)
- [x] **6.1b-core UniFFI Bridge Crate (`crates/rhm-android`)** (`dsh:deepseek-v4.1-flash`, `high`): `librhm_android.so` (`cdylib`/`rlib`) with `AndroidNodeConfig`, `AndroidNodeEvent`, `AndroidEventListener`, `AndroidDeviceBridge`, `RhmAndroidRuntime`; verified in workspace (`clippy` 0 warnings, doctests pass)
- [x] **6.1b-ui Android APK GUI & Foreground Service (`android/`)** (`native:Gemini Neon`): Kotlin + Jetpack Compose Material 3 UI (`RhmApp.kt`, `Theme.kt`, `MainActivity.kt`), `RhmForegroundService.kt` (WakeLock + WifiLock + notification quick actions), `RhmEngineBridge.kt`
- [x] **6.2a Embedded Tailscale Funnel `stateDir` + C-callbacks (`go/ts_funnel.go`)** (`dsh:deepseek-v4.1-flash`, `high`, 58s, no `cargo` in DSH): `StartTailscaleFunnelEx` + `rhm_ts_event_cb` (`state`, `auth_url`, `funnel_ready`, `error`), verified via CGO build
- [x] **6.2b Wire `StartTailscaleFunnelEx` + Android `dlopen("libtsfunnel.so")` (`tailscale_ffi.rs`, `server.rs`, `main.rs`)** (`dsh:deepseek-v4.1-flash`, `high`): `TailscaleEvent` trampoline, `NodeConfig.state_dir`, `--state-dir` CLI flag, Windows `LoadLibraryW` + Unix `extern "C"` + Android `dlopen`
- [x] **6.3a `DeviceBridge` trait & registry in `rhm-core`** (`dsh:deepseek-v4.1-flash`, `high`, no `cargo` in DSH): `crates/rhm-core/src/device_bridge.rs` verified — `cargo fmt`, `cargo clippy -p rhm-core --all-targets -- -D warnings` (0 warnings), `cargo test -p rhm-core` (158/158 pass, incl. 9 `device_bridge` tests)
- [x] **6.3b Kotlin Android SDK `DeviceBridge` impl + wire into `rhm-core/tools.rs`** (`dsh:deepseek-v4.1-flash`, `high`): `device_bridge_tool_definitions` + `dispatch_device_tool` wired in `tools.rs`, `AndroidDeviceBridgeImpl.kt` (1007 lines) written; **205/205 workspace tests PASS, 0 clippy warnings**
- [x] **6.4 UI Polish (QR, Client Config, Notification Toggles, Live Logs) & Release APK CI** (`native:Gemini Neon` + `dsh`, `low`): added `QrCodeDialog.kt` (ZXing QR for MCP URL & Client JSON), `Pause/Resume` toggle in UI + `RhmForegroundService` notification, `ClipboardManager` Main Looper marshalling in `AndroidDeviceBridgeImpl.kt`, `uniffi-bindgen` binary in `rhm-android`, and `.github/workflows/android-apk.yml` (`cargo-ndk` + Go `libtsfunnel.so` + UniFFI + Gradle)
- [x] **6.5 Phase 6 Native Verification** (`native-verifier`): `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` + `rhm-android --features bindgen-cli` (0 warnings), `cargo test --workspace` (205/205 + 3 doc-tests PASS), WSL2 Linux Xvfb/openbox (162/162 PASS); GitHub Actions `android-apk.yml` triggered on push

## Phase 8 — Skill Learning Loop & Curator (`docs/skill-learning-loop.md`)
- [ ] **8.1 Iteration 1 — MVP (`patch`, `propose`, Security Gate & `caller_nudge`)**: extend `manage_skills` in `rhm-core/src/tools_hub.rs` with `patch`, `propose`, `review`, `pin`, `adopt`; implement Security Gate (size cap, YAML frontmatter validation, secret scanner, prompt-injection guard); create `skill_learning.db` (`skill_meta`, `skill_proposals`) with `read_skill` telemetry (`use_count`, `last_used_at`); wire session tool-call / `error_then_recovery` counter and `caller_nudge` (`_rhm_hint`) in `rhm-node/src/server/mcp.rs`
- [ ] **8.2 Iteration 2 — Background Reviewer (`orchestrator`) & Web UI**: add sanitized `tool_events` ring buffer in `skill_learning.db` (7d / 5000 cap); implement `background_orchestrator` and `hybrid` modes via `rhm-core/src/orchestrator` restricted to `read_skill` + `manage_skills(propose)` after `idle_review_sec`; add `local_control.rs` endpoints and **Pending Skill Proposals** unified-diff UI (Approve / Reject / `write_approval` toggle / Pin / Adopt) in `crates/rhm-core/ui/shared_ui.js`
- [ ] **8.3 Iteration 3 — The Curator & Optional Python Eval**: spawn background `curator.rs` task in `rhm-node` (168h interval, >=2h idle, `origin='auto'` & `pinned=0` only, `stale` at 14d, `.archive/` move at 30d + restore); add optional `scripts/skill_curator_eval.py` for embedding-based duplicate detection and offline patch regression checks

> **Status:** Phase 6 (Native Android APK MVP, UI polish, Clipboard Looper fix, UniFFI `bindgen-cli`, and GitHub Actions APK CI) is complete and verified. Phase 8 design documented in `docs/skill-learning-loop.md`. Next: inspect GitHub Actions `Android APK` workflow run & test sideloaded `arm64-v8a` APK, or begin Phase 8.1 (Skill Learning Loop MVP).
