# Remote Harness MCP (Rust)

Full Rust rewrite of [remote-harness-mcp](https://github.com/LevRa7/remote-harness-mcp) targeting single-binary distribution, low memory footprint, native Windows UIA/DXGI automation, and high-throughput `axum`/`tokio` standalone MCP transport.

## Exposure Modes
- **Tailscale Funnel** (`tailscale funnel` -> local `rhm-node`)
- **Cloudflare Tunnel (no auth)** (`cloudflared tunnel` -> local `rhm-node`)

*(The legacy Python VPS bridge/gateway relay is intentionally excluded from the Rust port.)*

## Workspace Layout
- `crates/rhm-core` — MCP JSON-RPC 2.0 protocol types, security policies (`read_only`, `write_roots`, `.git` guards), and tool implementations.
- `crates/rhm-node` — Single-binary standalone HTTP/SSE MCP server (`127.0.0.1:8096`).

See `docs/PORT_PLAN.md` for the phased migration roadmap and `./TASKS.md` for live task status.
