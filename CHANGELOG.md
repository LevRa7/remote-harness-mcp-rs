# Changelog

All notable changes to `remote-harness-mcp-rs` are documented in this file.

## [Unreleased]

### 2026-12-01 — Phase 0: Environment, Workspace Scaffold & Orchestration Setup
- **Created** public repository [`LevRa7/remote-harness-mcp-rs`](https://github.com/LevRa7/remote-harness-mcp-rs) and local port directory `D:\MyProjects\remote-harness-mcp-rs` (commit `38ed9d8`).
- **Initialized** 3-crate Cargo workspace (`rhm-core`, `rhm-node`, `rhm-gateway`) with baseline MCP JSON-RPC 2.0 handler, `list_dir`, `read_file`, `GET /health`, and cross-platform GitHub Actions CI.
- **Installed** Rust (`rustup 1.29.3`, `rustc 1.100.1`, `stable-x86_64-pc-windows-msvc`) and Visual Studio Build Tools 2022 (`17.14.45`, C++ workload) on Matebook-Win; verified `cargo test --workspace` (2 passed) and `cargo clippy -- -D warnings`.
- **Added** DeepSeek Harness automation wrapper `scripts/run-dsh.ps1` targeting `opencode-go` / `deepseek-v4.1-flash` (`low` / `high` / `max` reasoning), plus `docs/PORT_PLAN.md`, `TASKS.md`, and `CHANGELOG.md`.
