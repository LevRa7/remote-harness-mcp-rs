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
- [ ] **2.3 Phase 2 Native Verification**

## Phase 3 — Standalone HTTP/SSE MCP Server, Shares & Node Utilities (`rhm-node`)
- [ ] **3.1 Streamable HTTP + SSE Transport & No-Auth / Token Modes** (`dsh`, `high`)
- [x] **3.2 Node Control, System Info/Vitals & Schedule** (`dsh:deepseek-v4.1-flash`, `high`): `crates/rhm-core/src/node_tools.rs` (v0.7.6 standalone `online: true`, dynamic `cd` workspace sync, POSIX disk & Linux TUN telemetry)
- [ ] **3.3 `share_file`, `serve_dir`, `share_gdrive`** (`dsh`, `high`)
- [ ] **3.4 Phase 3 Native Verification**

## Phase 4 — Native Windows Computer Use & Media (`rhm-core`)
- [ ] **4.1 Native Win32 `desktop_input` + COM UIA `get_tree`** (`dsh`, `high`)
- [x] **4.2a `win_places`** (`dsh:deepseek-v4.1-flash`, `low`): `crates/rhm-core/src/win_places.rs` (v0.7.6 `$*` filter, non-empty drives, XDG + WSL2 `/mnt/[a-z]`)
- [ ] **4.2b Native DXGI `screen_capture` + `read_media`** (`dsh`, `high`)
- [ ] **4.3 Phase 4 Native Verification**

## Phase 5 — Tailscale Funnel & Cloudflare Tunnel Setup, Self-Updater & Releases
- [ ] **5.1 Tailscale Funnel & Cloudflare Tunnel (no-auth) Setup CLI** (`dsh`, `high`)
- [ ] **5.2 Single-Binary Self-Updater & Cross-Platform Release CI** (`dsh`, `low`)
- [ ] **5.3 Final End-to-End Native Verification**
