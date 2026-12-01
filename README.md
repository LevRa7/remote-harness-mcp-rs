# Remote Harness MCP (Rust)

Full Rust rewrite of [remote-harness-mcp](https://github.com/LevRa7/remote-harness-mcp) targeting single-binary distribution, low memory footprint, native Windows UIA/DXGI automation, and high-throughput `axum`/`tokio` transports.

## Workspace Layout

- `crates/rhm-core` — MCP JSON-RPC 2.0 protocol types, security policies (`read_only`, `write_roots`), and core tool implementations (filesystem, search, shell, Windows UIA/capture).
- `crates/rhm-node` — Single-binary node executable supporting both standalone HTTP/SSE MCP server (`127.0.0.1:8096`) and WebSocket tunnel agent mode.
- `crates/rhm-gateway` — Async `axum` + `tokio` gateway relay for WebSocket node tunnels and MCP SSE/Streamable HTTP clients.

## Migration Roadmap (from Python v0.7.5)

1. **Phase 1 (Scaffold & Core Protocol)** — Workspace layout, JSON-RPC 2.0 MCP handler, `GET /health`, `POST /mcp`, basic FS/shell tools, CI matrix.
2. **Phase 2 (Fast Search & FS Index)** — Parallel `ignore`/`grep` (`ripgrep` engine) for `glob_find` & `grep_search`, SQLite FTS5 index (`rusqlite`).
3. **Phase 3 (Native Windows Computer Use)** — Direct Win32 `SendInput`, COM `IUIAutomation` (`get_tree` in ~10-40 ms), DXGI Desktop Duplication + in-memory JPEG encoding.
4. **Phase 4 (Auth, Tunnel & Gateway Parity)** — OAuth 2.1 PKCE S256 + consent UI, WebSocket tunnel reconnect/keepalive, `share_file`/`share_gdrive`, self-updater.

## Quick Start

```bash
# Run tests across all crates
cargo test --workspace

# Start standalone MCP node locally
cargo run -p rhm-node -- --host 127.0.0.1 --port 8096

# Start gateway relay
cargo run -p rhm-gateway -- --host 127.0.0.1 --port 8080
```
