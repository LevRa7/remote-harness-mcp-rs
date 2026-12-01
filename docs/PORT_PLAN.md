# Remote Harness MCP — Rust Port Plan

Source reference: `D:\MyProjects\Antigravity-mash` (`remote-harness-mcp` v0.7.5)  
Target repository: `D:\MyProjects\remote-harness-mcp-rs` (`LevRa7/remote-harness-mcp-rs`)

## Orchestration Model

- **Orchestrator**: plans phases, dispatches subagents, maintains `TASKS.md` and `CHANGELOG.md`, merges/commits verified milestones.
- **Implementation Subagents**: run `scripts/run-dsh.ps1` invoking DeepSeek Harness (`dsh --profile headless`) with provider `opencode-go` and model `deepseek-v4.1-flash`.
  - Valid `thinkingLevelMap` values for `deepseek-v4.1-flash`: `low`, `high`, `max` (`medium` is unsupported/null).
  - Reasoning selection: `high` for core logic, async/concurrency, OAuth/security, and Win32 COM/DXGI; `low` for docs, simple schemas, and mechanical wiring; `max` reserved for complex debugging.
- **Verification Subagents**: native Gemini subagents performing independent code review, parity checks against `D:\MyProjects\Antigravity-mash`, `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test --workspace`.

## Phases

### Phase 0 — Environment & Scaffold (Completed)
- GitHub repo `LevRa7/remote-harness-mcp-rs` + local directory `D:\MyProjects\remote-harness-mcp-rs`.
- Rust toolchain (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) + Visual Studio Build Tools 2022.
- 3-crate Cargo workspace (`rhm-core`, `rhm-node`, `rhm-gateway`), CI workflow, `scripts/run-dsh.ps1`.

### Phase 1 — Core Filesystem, Batch & Shell Tools (`rhm-core`)
- **Reasoning**: `high`
- Port from `core/mcp_tools.py` & `core/policies.py`:
  - `write_file` (atomic write, blocks `.git/hooks` and `.git/config`, enforces `read_only` / `write_roots`)
  - `edit_file` (exact substring replace, `replace_all`, optional `expected_sha256`)
  - `batch_read` (up to 16 read-only ops with `max_total_chars` and `time_budget_ms`)
  - `batch_edit` (up to 16 write/edit ops with `dry_run` and `stop_on_error`)
  - `bash_exec` (PowerShell/cmd/sh execution with timeout, truncation, pagination cursor)
  - `run_job`, `job_list`, `job_output`, `job_kill` (background process manager)
  - `git_status`, `git_diff` (read-only git inspection without hooks)

### Phase 2 — High-Speed Search & FTS5 Index (`rhm-core`)
- **Reasoning**: `high`
- Port from `core/fs_search.py` & `core/fs_index.py`:
  - `glob_find` & `grep_search` powered by `ignore` + `grep` (ripgrep engine, parallel traversal, `.gitignore`, SIMD)
  - `fs_index` backed by SQLite FTS5 (`rusqlite` bundled)

### Phase 3 — Standalone HTTP/SSE MCP Server & OAuth 2.1 (`rhm-node`)
- **Reasoning**: `high`
- Port from `core/server.py`, `core/paths.py`, `core/control.py`, `core/landing.py`:
  - Full MCP Streamable HTTP + SSE transport (`GET /sse`, `POST /mcp`, `POST /messages`, session IDs)
  - Bearer token auth, constant-time comparison, 0600 token storage
  - OAuth 2.1 PKCE S256, Consent UI, non-rotating 30-day refresh tokens, public DCR block by default
  - `node_control`, `mesh_status`, `system_info`, `system_vitals`, `schedule`

### Phase 4 — Native Windows Computer Use & Media (`rhm-core`)
- **Reasoning**: `high` (escalate to `max` if COM lifetimes need it)
- Port from `core/desktop_input.py` & `core/media.py`:
  - Direct Win32 `SendInput` (`move`, `click`, `drag`, `scroll`, `type_text`, `key_press`, `wait`, `sequence`)
  - Direct COM `IUIAutomation` `get_tree` (~10–40 ms target, zero PowerShell spawn)
  - Native DXGI / Win32 `screen_capture` with in-memory JPEG/PNG downscaling (`image` crate)
  - `read_media` (images, PDFs, audio metadata, base64 budgets)

### Phase 5 — WebSocket Tunnel Agent & Async Gateway (`rhm-node`, `rhm-gateway`)
- **Reasoning**: `high`
- Port from `core/agent.py`, `gateway.py`, `core/web_share.py`, `core/gdrive_transfer.py`:
  - `rhm-node --mode tunnel` with exponential backoff + jitter, single-instance lock, concurrent tool dispatch
  - `rhm-gateway` with WebSocket tunnel registry, per-user SSE stream cap (`MAX_SSE_PER_USER`), credential redaction
  - `share_file`, `serve_dir`, `share_list`, `unshare`, `share_gdrive` (OAuth 2.0 Device Flow)

### Phase 6 — Cross-Platform Releases & Self-Updater
- **Reasoning**: `low` / `high`
- Port `core/updater.py` (single-binary GitHub release download + SHA-256 verification + atomic swap)
- Release CI matrix: `x86_64-pc-windows-msvc`, `x86_64/aarch64-unknown-linux-musl`, `aarch64/x86_64-apple-darwin`, `aarch64-linux-android`
