# Port Tasks & Status

## Phase 0 — Environment & Scaffold
- [x] Create GitHub repo `LevRa7/remote-harness-mcp-rs` and local folder `D:\MyProjects\remote-harness-mcp-rs`
- [x] Install Rust (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) and Visual Studio Build Tools 2022
- [x] Verify baseline `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`
- [x] Configure DeepSeek Harness runner (`scripts/run-dsh.ps1`) with `opencode-go` / `deepseek-v4.1-flash`
- [x] Initialize `docs/PORT_PLAN.md`, `TASKS.md`, and `CHANGELOG.md`

## Phase 1 — Core Filesystem, Batch & Shell Tools (`rhm-core`)
- [/] **1.1 Filesystem & Batch Tools** (`dsh:deepseek-v4.1-flash`, reasoning=`high`): `write_file`, `edit_file`, `batch_read`, `batch_edit`, `NodePolicy` security guards (`.git/hooks`, `.git/config`, `read_only`, `write_roots`) + unit tests
- [ ] **1.2 Shell, Jobs & Git Tools** (`dsh:deepseek-v4.1-flash`, reasoning=`high`): `bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill`, `git_status`, `git_diff` + unit tests
- [ ] **1.3 Phase 1 Verification** (`native-verifier`): code review, parity check vs `Antigravity-mash/core/mcp_tools.py`, `cargo fmt`, `cargo clippy`, `cargo test`

## Phase 2 — High-Speed Search & FTS5 Index (`rhm-core`)
- [ ] **2.1 Parallel Search** (`dsh:deepseek-v4.1-flash`, reasoning=`high`): `glob_find` & `grep_search` (`ignore` + `grep`)
- [ ] **2.2 SQLite FTS5 Index** (`dsh:deepseek-v4.1-flash`, reasoning=`high`): `fs_index` (`rusqlite`)
- [ ] **2.3 Phase 2 Verification** (`native-verifier`)

## Phase 3 — Standalone HTTP/SSE MCP Server & OAuth 2.1 (`rhm-node`)
- [ ] **3.1 SSE + Streamable HTTP & Auth** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **3.2 OAuth 2.1 PKCE S256 & Consent UI** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **3.3 Node Control, System Info/Vitals & Schedule** (`dsh:deepseek-v4.1-flash`, reasoning=`low`)
- [ ] **3.4 Phase 3 Verification** (`native-verifier`)

## Phase 4 — Native Windows Computer Use & Media (`rhm-core`)
- [ ] **4.1 Native Win32 `desktop_input` + COM UIA `get_tree`** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **4.2 Native DXGI `screen_capture` + `read_media`** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **4.3 Phase 4 Verification** (`native-verifier`)

## Phase 5 — Tunnel Agent, Gateway & Shares (`rhm-node`, `rhm-gateway`)
- [ ] **5.1 WebSocket Tunnel Agent & Gateway Relay** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **5.2 `share_file`, `serve_dir`, `share_gdrive`** (`dsh:deepseek-v4.1-flash`, reasoning=`high`)
- [ ] **5.3 Phase 5 Verification** (`native-verifier`)

## Phase 6 — Self-Updater & Release Matrix
- [ ] **6.1 Single-binary Self-Updater & Cross-Platform Release CI** (`dsh:deepseek-v4.1-flash`, reasoning=`low`)
- [ ] **6.2 Final End-to-End Verification** (`native-verifier`)
