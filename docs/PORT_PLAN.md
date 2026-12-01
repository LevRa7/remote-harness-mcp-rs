# Remote Harness MCP — Rust Port Plan

Source reference: `D:\MyProjects\Antigravity-mash` (`remote-harness-mcp` v0.7.5)  
Target repository: `D:\MyProjects\remote-harness-mcp-rs` (`LevRa7/remote-harness-mcp-rs`)

## Scope & Architecture Decision

- **Standalone-only architecture (`rhm-core` + `rhm-node`)**: VPS bridge/gateway (`gateway.py`) and WebSocket tunnel agent (`core/agent.py`) are **explicitly excluded** from the Rust port (`crates/rhm-gateway` to be removed on next cleanup commit).
- **Supported exposure / installation modes ONLY**:
  1. **Tailscale Funnel** (`tailscale funnel` proxying to local `rhm-node` on `127.0.0.1:8096`)
  2. **Cloudflare Tunnel (no auth)** (`cloudflared tunnel` proxying to local `rhm-node` without OAuth / Cloudflare Access)

## Orchestration Model

- **Orchestrator**: plans phases, dispatches granular parallel subagents on non-overlapping files, maintains `./TASKS.md` and `./CHANGELOG.md`, merges/commits verified milestones.
- **Implementation Subagents**: run `scripts/run-dsh.ps1` invoking DeepSeek Harness (`dsh --profile headless`) with provider `opencode-go` and model `deepseek-v4.1-flash`.
  - Valid `thinkingLevelMap` values: `low`, `high`, `max` (`medium` is unsupported/null).
  - Reasoning selection: `high` for core logic, security/policy, concurrency, and Win32 COM/DXGI; `low` for git wrappers, CLI flags, docs, and simple schemas; `max` reserved for complex debugging.
- **Verification Subagents**: native Gemini subagents performing independent code review, parity checks against `D:\MyProjects\Antigravity-mash`, `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test --workspace`.

## Phases

### Phase 0 — Environment & Scaffold (Completed)
- GitHub repo `LevRa7/remote-harness-mcp-rs` + local folder `D:\MyProjects\remote-harness-mcp-rs`.
- Rust toolchain (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) + Visual Studio Build Tools 2022.
- Cargo workspace, CI workflow, `scripts/run-dsh.ps1`.

### Phase 1 — Core Filesystem, Batch, Shell & Git Tools (`rhm-core`)
- **1.1 Filesystem & Batch Tools** (`dsh`, `high`): `write_file`, `edit_file`, `batch_read`, `batch_edit`, `NodePolicy` guards + native verifier fixes.
- **1.2a Shell & Background Jobs** (`dsh`, `high`): `bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill` (`shell_tools.rs`).
- **1.2b Read-Only Git Tools** (`dsh`, `low`): `git_status`, `git_diff` without shell or hooks (`git_tools.rs`).
- **1.3 Integration, Cleanup (`rhm-gateway` removal) & Native Verification**.

### Phase 2 — High-Speed Search & FTS5 Index (`rhm-core`)
- **2.1 Parallel Search** (`dsh`, `high`): `glob_find` & `grep_search` (`ignore` + `grep` ripgrep engine).
- **2.2 SQLite FTS5 Index** (`dsh`, `high`): `fs_index` (`rusqlite` bundled).
- **2.3 Phase 2 Native Verification**.

### Phase 3 — Standalone HTTP/SSE MCP Server & Node Utilities (`rhm-node`)
- **3.1 Streamable HTTP + SSE Transport** (`dsh`, `high`): `GET /`, `GET /health`, `GET /sse`, `POST /mcp`, `POST /messages`, session management, optional bearer token / no-auth mode for Cloudflare Tunnel.
- **3.2 Node Control, System Info/Vitals & Schedule** (`dsh`, `low`): `node_control`, `mesh_status`, `system_info`, `system_vitals`, `schedule`.
- **3.3 Local Public Shares & Google Drive Transfer** (`dsh`, `high`): `share_file`, `serve_dir`, `share_list`, `unshare`, `share_gdrive` (OAuth 2.0 Device Flow).
- **3.4 Phase 3 Native Verification**.

### Phase 4 — Native Windows Computer Use & Media (`rhm-core`)
- **4.1 Native Win32 `desktop_input` + COM UIA `get_tree`** (`dsh`, `high`): direct `SendInput` + `IUIAutomation` (~10–40 ms target).
- **4.2 Native DXGI `screen_capture` + `read_media`** (`dsh`, `high`): in-memory JPEG/PNG downscaling (`image`), PDF/audio/image MCP blocks.
- **4.3 Phase 4 Native Verification**.

### Phase 5 — Tailscale Funnel & Cloudflare Tunnel Installers, Self-Updater & Releases
- **5.1 Installers / Setup CLI** (`dsh`, `high`): built-in `rhm-node setup` for **Tailscale Funnel** and **Cloudflare Tunnel (no auth)** only (no VPS gateway).
- **5.2 Single-Binary Self-Updater & Cross-Platform Release CI** (`dsh`, `low`): GitHub release download + SHA-256 verify + atomic swap (`windows-msvc`, `linux-musl` x86_64/aarch64, `apple-darwin`, `aarch64-linux-android`).
- **5.3 Final End-to-End Native Verification**.
