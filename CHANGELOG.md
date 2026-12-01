# Changelog

All notable changes to `remote-harness-mcp-rs` are documented in this file.

## [Unreleased]

### 2026-12-02 — Scope Update & Phase 1.1 Native Audit
- **Updated** `docs/PORT_PLAN.md` and `./TASKS.md` to drop the VPS bridge/gateway (`rhm-gateway`) and WebSocket tunnel mode; the Rust port now targets standalone `rhm-node` exposed exclusively via **Tailscale Funnel** or **Cloudflare Tunnel (no auth)**.
- **Completed** Phase 1.1 implementation (`policy.rs`, `fs_tools.rs`, `tools.rs`, `rhm-node` CLI `--write-root`), replaced temporary `vendor/sha2` with crates.io `sha2 = "0.10.9"` (32/32 tests pass, 0 clippy warnings).
- **Completed** Phase 1.1 Native Verifier audit (`NEEDS_FIX`): logged 4 concrete fixes (MCP `tools/call` response envelope, `normalize_lexically` consecutive `..` bug, Windows `write_roots` case-insensitivity/normalization, and optional `mode` param on `write_file`).
- **Started** parallel Phase 1.2a (`shell_tools.rs`, `reasoning=high`) and Phase 1.2b (`git_tools.rs`, `reasoning=low`) DSH subagents.

### 2026-12-01 — Phase 0: Environment, Workspace Scaffold & Orchestration Setup
- **Created** public repository [`LevRa7/remote-harness-mcp-rs`](https://github.com/LevRa7/remote-harness-mcp-rs) and local port directory `D:\MyProjects\remote-harness-mcp-rs` (commit `38ed9d8`).
- **Initialized** Cargo workspace (`rhm-core`, `rhm-node`, `rhm-gateway`), CI workflow, `scripts/run-dsh.ps1` (`opencode-go` / `deepseek-v4.1-flash`), `docs/PORT_PLAN.md`, `./TASKS.md`, and `./CHANGELOG.md` (commit `a57bf08`).
- **Installed** Rust (`rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) and Visual Studio Build Tools 2022 (`17.14.45`) on Matebook-Win.
