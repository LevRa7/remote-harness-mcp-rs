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

## Security Architecture (v0.4.1+ / `799c2fc`)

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

### Transport & Authentication

- **Fail-closed bearer token enforcement**: authentication is enabled by default. `rhm-node` refuses
  to start if no non-empty `--token` or `--token-file` is available unless `--no-auth` is
  explicitly passed — there is no silent fallback to an unauthenticated open mode.
- **Owner-only secret storage (`0o600`)**: `.mcp_token`, `.mcp_password_hash`, `orchestrator.json`,
  and the desktop application's `DesktopConfig` (`config.json`, written atomically via a temporary
  file) are persisted with `0o600` permissions on Unix.
- **Optional second-factor password (2FA)**: an additional password can be required on top of the
  token (`rhm password set`, or `--password` / `RHM_PASSWORD`). The password is stored only as a
  salted hash (`v1:<salt>:<hash>`, 100,000 stretched SHA-256 rounds) in a `0o600` file, never in
  cleartext. Clients supply it as `<token>:<password>` or via the `X-RHM-Password` header.
- **Bearer & 2FA rate limiting with loopback-only proxy header trust**: `AuthRateLimiter` enforces a
  sliding-window lockout (5 failures per 60 seconds) across both bearer token and 2FA password
  checks. `client_rate_limit_key` trusts `X-Rhm-Client-Ip` / `Tailscale-User-Login` (when Tailscale
  Funnel is active) or `CF-Connecting-IP` (when Cloudflare Tunnel is active) **only** when the TCP
  peer is loopback; direct remote peers cannot spoof forwarding headers to evade rate limiting.
- **Web UI hardening headers**: built-in Web UI responses apply `Content-Security-Policy`
  (`default-src 'self'`, `script-src 'self' 'unsafe-inline'`, `style-src 'self' 'unsafe-inline'`,
  `img-src 'self' data:`, `connect-src 'self'`, `font-src 'self' data:`, `object-src 'none'`,
  `base-uri 'self'`, `form-action 'self'`, `frame-ancestors 'none'`), `X-Frame-Options: DENY`,
  `X-Content-Type-Options: nosniff`, and `Cache-Control: no-store`. Published share responses also
  apply `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`.
- **Redacted `GET /` & `GET /health`**: non-browser `GET /` probes and `GET /health` return the full
  node/workspace status payload **only** to direct, non-proxied, `Origin`-free loopback callers or
  authenticated callers (valid bearer token or web session cookie). Unauthenticated external callers
  receive only the minimal liveness payload (`status`, `ok`, `version`).
- **Strict origin & `/local/control` boundary**: cross-origin browser requests are rejected by the
  origin/CORS gate, and `/local/control` accepts only direct loopback, proxy-header-free,
  `Origin`-free requests.

> A URL containing a token is itself a credential — treat `/mcp?token=...` links as secrets and never
> share them in plain text or untrusted channels (or set `RHM_STRICT_HEADER_AUTH=1` to require
> `Authorization: Bearer` headers and reject `?token=` query parameters).

### Sandbox, Path Policy & Git Isolation

- **Unified path validation (`NodePolicy::resolve_path_checked`)**: every tool that accepts a
  caller-supplied path resolves it through `NodePolicy::resolve_path_checked`, applying lexical
  normalization, SEC-05 sensitive-path checks, and workspace sandbox confinement.
- **SEC-05 sensitive path protection**: reads, writes, directory listings, search walks, indexers,
  archives, and shares categorically block access to:
  - RemoteHarnessMCP config/state directories (`RemoteHarnessMCP`, `remote-harness-mcp`,
    `.remote-harness-mcp`, `.rhm-node`, `.tsnet-state`);
  - node credential and orchestrator files (`.mcp_token`, `.mcp_password_hash`, `orchestrator.json`,
    `gdrive_token.json`, `gdrive_client.json`);
  - user credential directories (`~/.ssh`, `~/.aws`, `~/.dsh`, `~/.gnupg`, `~/.kube`).
  Checks normalize Windows NTFS alternate data streams (`::$DATA`) and trailing dots/spaces, resolve
  symlinked/junctioned walk roots (`canonical_base` in `fs_search`), and track
  `renamed_canonical_dirs` so symlinked home credential directories cannot be read under an alias.
- **SEC-12 `.git` metadata protection**: `is_protected_git_path` blocks tool writes to `.git`,
  `.git/hooks/*`, `.git/config`, `.git/config.worktree`, `.git/commondir`, `.git/gitdir`, and
  nested `.git/modules/**` and `.git/worktrees/**` metadata (case-insensitive, with Windows NTFS
  alternate data stream and trailing dot/space normalization).
- **Git command isolation (`git_tools`)**: `git` subprocesses run with `--literal-pathspecs`,
  `GIT_CEILING_DIRECTORIES` pinned to the active sandbox/workspace parent (preventing upward repo
  discovery into a parent directory), `core.hooksPath` pointed at `/dev/null` (`NUL` on Windows),
  `core.fsmonitor=false`, `protocol.ext.allow=never`, and validated relative pathspecs.
- **`node_control` runtime guards**: the server overwrites caller-supplied `_origin` on remote
  requests (defaulting unstamped calls to `"mcp"`), enforces the `remote_control` lock, blocks
  remote mutating `node_control` actions while `paused` (allowing only `status` or
  `_origin == "local"`), and prevents remote `mcp` callers from lifting `read_only`, disabling
  `sandbox`, enabling sandbox `network`, or using `cd`/`sandbox` to escape an active sandbox root.
- **Audit logging**: every MCP call is logged in real time for review and incident response.

### Orchestrator & Funnel

- **SSRF & DNS-rebinding protection (`SsrfSafeDnsResolver`)**: both the HTTP subagent runner
  (`runner_http`) and endpoint model-discovery / connectivity test (`discovery`) disable HTTP
  redirects (`Policy::none()`) and attach `SsrfSafeDnsResolver` to `reqwest`, validating resolved
  IPs up front and again at connect time (`validate_resolved_ips`) to close DNS-rebinding TOCTOU
  windows and block private, loopback-bypass/metadata, and link-local SSRF targets where
  disallowed. HTTP subagents are also restricted to a curated tool allowlist
  (`is_subagent_tool_allowed`) and redact API keys/header secrets from errors and output.
- **YAML escaping in `runner_cli`**: generated `dsh` configuration patches (`build_dsh_patch_yaml`)
  quote all scalars via `yaml_quote_scalar` and reject control characters, newlines, and Unicode line
  separators (`\u{2028}`, `\u{2029}`) to prevent YAML injection.
- **`_origin == "local"` privilege boundaries**: transport layers stamp `_origin` authoritatively so
  remote callers cannot spoof local operator provenance. High-trust `orchestrator_config` mutations
  (enablement, enforcement settings, custom CLI harnesses, API endpoints, manifests) reject remote
  MCP callers, and `orchestrator_lease` `list`, `revoke`, and `revoke_all` strictly require
  `_origin == "local"`. Remote lease minting cannot bypass workspace containment or mint wildcard
  scopes.
- **Scoped write leases (`LeaseManager`, `enforcement_mode = "lease"`)**: subagents receive
  short-lived, TTL-bounded grants (default `600s`, clamped to `30..=3600s`, capped at `128` active
  leases) that constrain writable `scope_paths` and shell execution.
- **Android Funnel parity (`go/internal/funnelproxy`) & `TSFUNNEL_AUTH_KEY`**: both the desktop/CLI
  `ts_funnel.go` bridge and Android `cmd/tsfunnel-android` share `go/internal/funnelproxy`, which
  blocks `/local/*` with `403 Forbidden`, validates bearer / `<token>:<password>` credentials in
  constant time (honoring `RHM_STRICT_HEADER_AUTH`), strips untrusted `Tailscale-User-Login`,
  `X-Forwarded-Host`, `X-Forwarded-Proto`, and `X-Rhm-Client-Ip` headers, and sets
  `X-Rhm-Client-Ip` from `r.RemoteAddr`. Tailscale auth keys are passed via `TSFUNNEL_AUTH_KEY`
  in the subprocess environment (explicitly unset when empty) rather than process arguments.

### Desktop, Installer & Self-Updater

- **Desktop WebView2 / WebView hardening (`rhm-desktop`)**:
  - `with_navigation_handler` (`is_allowed_webview_navigation`) restricts navigation to
    `about:blank` and loopback/app origins (`localhost`, `127.0.0.1`, `[::1]`, `wry.localhost`)
    without userinfo, blocking external URLs, `file://`, `javascript:`, and `data:`.
  - `with_new_window_req_handler` rejects all popup window requests (`false`).
  - `with_drag_drop_handler(|_| true)` intercepts drag-and-drop events so dropped files never trigger
    WebView file navigation.
  - `with_devtools(cfg!(debug_assertions))` disables DevTools in release builds.
  - On Windows, WebView2 user data is stored in `%LOCALAPPDATA%\RemoteHarnessMCP\WebView2`
    (falling back to `%APPDATA%` if unset) rather than alongside the executable.
- **Browser launch allowlist (`open_url_in_browser`)**: both `rhm-node` and `rhm-desktop` validate
  URLs via `is_safe_browser_url` (requiring `http://` or `https://`, dot-qualified host authority
  without userinfo, length cap, RFC 3986 byte allowlist, and well-formed `%HH` percent-encodings)
  and invoke `System32\rundll32.exe` directly on Windows (never `cmd /C`).
- **Safe Windows uninstaller self-cleanup (`rhm-installer`)**: encodes PowerShell single-quoted
  literal paths in UTF-16LE base64 and runs `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand`
  (never `cmd /C`), removing only the uninstaller binary and deleting the install directory only if
  it is empty (`[System.IO.Directory]::Delete(..., $false)`).
- **Manifest traversal & Zip-bomb caps (`rhm-installer`)**: `.rhm-install-manifest.json` entries are
  validated with `is_safe_installed_file_name` (rejecting empty names, `/`, `\`, `:`, NUL, and
  multi-component paths) to block path traversal during uninstall. ZIP extraction streams via
  `extract_zip_entry_limited` with `MAX_EXTRACTED_ENTRY_BYTES` (`200 MiB` per entry; downloads
  capped at `150 MiB` and `SHA256SUMS` at `1 MiB`) and deletes partial files on overflow.
- **Verified releases & `https://api.github.com` token pinning**: official binaries ship only
  through this repository's [GitHub Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases)
  with `SHA256SUMS`. Both `install.sh` / `rhm-installer` and `rhm-core::updater` (`mesh_update`)
  verify SHA-256 digests fail-closed before writing or swapping binaries, and `updater::is_github_api_url`
  pins optional GitHub API bearer tokens strictly to `https://api.github.com` (never forwarded to
  redirects or lookalike hosts).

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
