# Security Policy

`remote-harness-mcp-rs` is a **local-first, standalone Rust node**. It does not depend on any
third-party relay infrastructure operated by this project, and it never contacts hosts other than
those you explicitly configure or those required by the identity/tunnel providers you choose to use.

---

## Advisory Clarification: `GHSA-6j9r-p7q3-pvv7` / `MAL-2026-20962` (Dec 2, 2026)

> **This advisory does NOT apply to `remote-harness-mcp-rs`.**

The advisory applies **only** to the **deprecated legacy Python npm wrapper** named
`remote-harness-mcp` (affected versions **v0.4.5** and **v0.5.1**). That legacy package shipped a
**hardcoded remote installer URL**, which is the root cause described in the advisory.

| | Legacy npm `remote-harness-mcp` | This project (`remote-harness-mcp-rs`) |
|---|---|---|
| Language / distribution | Python wrapper, published on **npm** | Independent **Rust** rewrite, **not** published on npm |
| Hardcoded remote installer URL | **Yes** (advisory root cause) | **None** |
| Hardcoded external relays / VPS hosts | Yes (advisory scope) | **None** |
| Status | Deprecated / legacy | Actively maintained |

`remote-harness-mcp-rs` is an **independent Rust rewrite** of that earlier idea. Specifically:

- It is **not published** under the `remote-harness-mcp` npm package, and shares no code with it.
- It contains **no hardcoded remote installers** and **no hardcoded relays, VPS hosts, or beacon
  endpoints**. Distribution is exclusively via this repository's own
  [GitHub Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases), verified with
  `SHA256SUMS`.
- The only network destinations contacted at runtime are the services **you** choose:
  the **GitHub Releases API** (self-update), **Tailscale**, **Cloudflare**, or **Google OAuth**
  (optional Google Drive sharing). None are hardcoded relays operated by this project.

If you are looking for remediation guidance for the legacy npm package, consult that package's own
advisory. No action is required for `remote-harness-mcp-rs`.

---

## Security Architecture

### Local-first by default

The node binds to **loopback** (`127.0.0.1`, default port `18096`) unless you explicitly ask for
remote exposure. Nothing is reachable off-machine until you opt in.

### Zero hardcoded external relays or VPS hosts

There are no vendor-operated relays, no hardcoded VPS/telemetry endpoints, and no hidden remote
control channels in this codebase. The project operates no server-side infrastructure on your behalf.

### Explicit, user-controlled exposure

Remote access is **opt-in** and happens only through tunnels you own and control:

| Mode | Description |
|---|---|
| **Loopback** (default) | Node is reachable only from the local machine. |
| **Tailscale Funnel** | Runs inside **your own** Tailscale account via embedded `tsnet`; uses your own Funnel hostname and Let's Encrypt certificates. |
| **Cloudflare Quick Tunnel** | Runs through **your own** `cloudflared` instance on a `*.trycloudflare.com` hostname. |

All three modes are selected explicitly (`--funnel`, `--cloudflare`, or plain loopback) — there is no
implicit or silent exposure to the public internet.

### Authentication

- **Bearer token authentication** is required for all MCP and control endpoints. The node generates
  and persists a token; you supply it yourself via `--token`.
- **Optional second-factor password (2FA)**: an additional password can be required on top of the
  token (`rhm password set`, or `--password` / `RHM_PASSWORD`). The password is stored only as a
  salted hash (`v1:<salt>:<hash>`, 100,000 stretched SHA-256 rounds) in a `0600` file, never in
  cleartext. Clients supply it as `<token>:<password>` or via the `X-RHM-Password` header.
- Failed authentication attempts are subject to **rate limiting** to slow brute-force attempts.

> A URL containing a token is itself a credential — treat `/mcp?token=...` links as secrets and never
> share them in plain text or untrusted channels.

### Isolation and least privilege

- **Read-only mode**: instantly switch the node to `read_only` to block all mutating tools
  (`write_file`, `edit_file`, `bash_exec`, …) without restarting.
- **Workspace isolation**: choose `off`, `strict`, or `with_network`. In sandbox modes, filesystem
  access is confined to the configured workspace root.
- **`.git` write protection**: repository metadata is protected from modification through tools.
- **Pause / resume**: immediately suspend all tool execution while keeping the node online.
- **Audit logging**: every MCP call is logged in real time for review and incident response.

### Supply chain: verified releases

- Official binaries ship only through this repository's
  [GitHub Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases).
- Every release publishes a **`SHA256SUMS`** file. `install.sh` downloads it and **aborts the
  installation** on checksum mismatch (fail-closed). The in-app self-updater
  (`mesh_update`) likewise verifies SHA-256 before swapping binaries.

```bash
# Verify a downloaded release binary yourself
sha256sum -c SHA256SUMS --ignore-missing
```

---

## Reporting a Vulnerability

Please **do not** open a public issue for security vulnerabilities.

Report vulnerabilities privately using
[**GitHub Security Advisories**](https://github.com/LevRa7/remote-harness-mcp-rs/security/advisories/new)
("Report a vulnerability" on the Security tab of this repository).

Include, if possible:

- A description of the vulnerability and its impact;
- Affected version(s) and platform(s);
- Steps to reproduce, or a proof-of-concept;
- Any suggested mitigation.

**Expected response:** we aim to acknowledge reports within **7 days** and provide a triage or fix
timeline within **30 days**. We will coordinate disclosure with you and credit you in the advisory
unless you prefer to remain anonymous.

Please also **do not** report issues belonging to the legacy Python npm package
`remote-harness-mcp` here — see the clarification above; those belong to that package's advisory.

---

## Supported Versions

Security fixes are provided for the latest released `0.x` line. Please upgrade to the newest
[release](https://github.com/LevRa7/remote-harness-mcp-rs/releases) before reporting.

---

## License

MIT — see [LICENSE](LICENSE).
