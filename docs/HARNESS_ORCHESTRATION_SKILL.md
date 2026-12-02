# CLI Harness Orchestration Skill & Reference

Complete operational guide for orchestrating local AI coding CLI harnesses (`opencode`, `dsh`, `agy`, `codex`, `claude`, `omp`, `kimi`, `copilot`) via `remote-harness-mcp` (`orchestrator_status`, `orchestrator_dispatch`, `orchestrator_jobs`).

## General Orchestration & Model Caching Rules

1. **Model Discovery & Freshness Cache**:
   - Every built-in CLI harness queries its own CLI or runtime catalog during `Scan Machine` and caches `discovered_models`, `providers`, and `models_updated_at_unix_ms` in `orchestrator.json`.
   - Cached model lists auto-refresh asynchronously in the background when older than **6 hours** (`DEFAULT_MODEL_CACHE_TTL_MS`) during `orchestrator_status`, `orchestrator_dispatch`, or desktop startup.
   - Transient probe failures preserve previously cached models rather than wiping them.
2. **Routing & Dispatch**:
   - Call `orchestrator_status` first to confirm enabled targets, `allowed_models` (or `discovered_models`), and `mutates_workspace` policy constraints.
   - Always pass `target` (`cli:<id>` or `api:<id>`) and an exact `model` string from the harness's listed models.
   - Never run two workspace-mutating tasks on the same files in parallel; parallelize read-only analysis/review tasks freely.

---

## 1. OpenCode (`cli:opencode`)

- **Model Discovery**:
  - Primary CLI: `opencode models` (filter by provider: `opencode models <provider>`, force refresh: `opencode models --refresh`, verbose metadata: `opencode models --verbose`).
  - Cache & Config: `~/.cache/opencode/models.json` (models.dev catalog), `~/.config/opencode/opencode.json` (custom provider models), `~/.local/share/opencode/auth.json` (top-level authenticated provider keys only, e.g. `google`, `opencode-go`, `anthropic`, `openai`).
  - Model ID format: `provider/model` (e.g. `google/gemini-3.1-pro`, `opencode-go/kimi-k3`). OpenCode v2 also supports reasoning variants inline via `provider/model#variant` (e.g. `openai/gpt-6.1-sol#high`).
- **Headless Execution**:
  - `opencode run -m <provider/model> --format json "<prompt>"` (v2 also supports `--standalone` and `--auto`).
- **Windows & Orchestrator Quirks**:
  - **v2 `$PWD` bug**: `opencode run` resolves workspace from `process.env.PWD ?? process.cwd()`. Always set `PWD=<cwd>` in child env (handled automatically by `runner_cli.rs`).
  - **Plugin slowdown**: Community plugins pinned to `@latest` (e.g. `opencode-antigravity-auth@latest`) can cause `opencode models` to hang on Windows while Bun checks the registry; `rhm-core` merges `~/.cache/opencode/models.json` for authenticated providers so all `opencode-go/*` and `google/*` models remain available.

---

## 2. DeepSeek Harness (`cli:dsh` / `@deepseek-ai/dsh`)

- **Model Discovery**:
  - No standalone `dsh models` subcommand exists.
  - Primary inspection: `dsh --profile headless --dump-config` (composed Cordis tree) + `~/.dsh/profiles/{headless,web,tui,desktop}/cordis*.yml` + `~/.dsh/storages/session_projcache/sessions/*.json` + bundled `@earendil-works/pi-ai/dist/providers/data/<provider>.json` queried via `ELECTRON_RUN_AS_NODE=1`.
  - Model ID format: `deepseek-flash`, `deepseek-v4-pro`, `deepseek-chat`, `deepseek-reasoner` for DeepSeek, or `provider/model` (e.g. `opencode-go/deepseek-v4.1-flash`, `opencode-go/kimi-k3`, `opencode-go/claude-haiku-5-5`).
- **Headless Execution**:
  - `dsh --profile headless [--patch <model-override.yml>] --permission-mode <read-only|workspace-write|danger-full-access> --approval-policy never -` (prompt via stdin; `dsh run` was removed; `--json` emits NDJSON events).
  - Model selection has no `--model` CLI flag; `rhm-core` generates a temporary `--patch` YAML overlay setting `llm-pi-ai` provider and `agent-default-model`.
- **Windows & Orchestrator Quirks**:
  - Launcher flags (`--profile`, `--patch`) **must** precede app flags (`--permission-mode`, `--approval-policy`, `--json`).
  - `headless` profile disables GUI `.credentials.yaml` by default; API keys must come from env vars (`rhm-core` auto-bridges `OPENCODE_API_KEY` for `opencode-go`).
  - On Windows Electron installs, `rhm-core` invokes `DeepSeek Harness.exe` with `ELECTRON_RUN_AS_NODE=1` and `app.asar/.../@deepseek-ai/dsh/lib/bin.js`.
  - If Windows ACL sandbox fails with `SetNamedSecurityInfoW failed (Win32 5)` on Admin-owned folders, fix folder ownership or use `--permission-mode danger-full-access`.

---

## 3. Antigravity CLI (`cli:agy`)

- **Model Discovery**:
  - `agy models` — prints TSV/text model slugs (e.g. `gemini-4-hydrogen-high`, `gemini-4-hydrogen-medium`, `gemini-4-hydrogen-low`, `gemini-4-hydrogen-xhigh`). Do **not** pass `list` or `--output-format json` to `agy models`.
- **Headless Execution**:
  - `agy -p "<prompt>" --model <slug> --mode auto --output-format json` (also supports `--effort low|medium|high|xhigh|max`, `--json-schema`, `--disable-slash-commands`, `--print-timeout 5m`, `--dangerously-skip-permissions`).
- **Config & Auth**:
  - `~/.gemini/antigravity-cli/settings.json`; OAuth tokens in OS credential store (Windows Credential Manager / macOS Keychain).
- **Windows & Orchestrator Quirks**:
  - Unapproved tool calls in headless mode can soft-deny to `stderr` while exiting `0`; always inspect JSON `status` and `stderr`.
  - `--mode auto` requires Windows 11 24H2 (Aug 2026+) sandbox support; on older builds it falls back to `default`.

---

## 4. OpenAI Codex CLI (`cli:codex`)

- **Model Discovery**:
  - Primary CLI: `codex debug models` (live JSON catalog) or `codex debug models --bundled` (offline bundled JSON catalog).
  - Supplement: `~/.codex/config.toml` (`model`, `model_provider`, `[model_providers.<id>]` with `wire_api = "responses"`).
- **Headless Execution**:
  - `codex exec --cd <cwd> -m <model> --sandbox <read-only|workspace-write> -a never -` (reads prompt from stdin; optional `--json`, `-o <file>`, `--output-schema`, `--ephemeral`, `--skip-git-repo-check`).
- **Windows & Orchestrator Quirks**:
  - `--full-auto` was removed; use `--sandbox workspace-write` or `--approve-for-me`.
  - Outside Git repos, pass `--skip-git-repo-check`.
  - Scope `CODEX_API_KEY` only to the `codex exec` subprocess.

---

## 5. Anthropic Claude Code (`cli:claude`)

- **Model Discovery**:
  - No `claude models` CLI subcommand. Reads `~/.claude/settings.json` (`model`, `availableModels`, `env.ANTHROPIC_MODEL`, `env.ANTHROPIC_DEFAULT_*_MODEL`) and provides official aliases: `sonnet`, `opus`, `haiku`, `opusplan` (plus full API/Bedrock/Vertex IDs).
- **Headless Execution**:
  - `claude -p "<prompt>" --model <alias|id> --output-format json` (runs in subprocess `cwd`; supports `--permission-mode default|acceptEdits|plan|auto|dontAsk|bypassPermissions`, `--allowedTools`, `--permission-prompts none`, `--bare`, `--no-session-persistence`, `--max-turns`, `--max-budget-usd`).
- **Windows & Orchestrator Quirks**:
  - Without `--allowedTools` or a non-default `--permission-mode`, tool calls in `-p` mode are silently denied.
  - Native Windows does not support built-in Bash sandboxing (requires WSL 2); uses Git Bash (`CLAUDE_CODE_GIT_BASH_PATH`) or PowerShell fallback.
  - Piped `stdin` is capped at 10 MB.

---

## 6. Oh My Pi (`cli:omp`)

- **Model Discovery**:
  - `omp models --json` (returns structured JSON with `provider`, `id`, `selector`, `limits`, `cost`); force refresh via `omp models refresh`.
  - Config/cache: `~/.omp/agent/config.yml`, `models.yml`, `models.db`.
- **Headless Execution**:
  - `omp --cwd <cwd> -p --mode json --model <provider/id> "<prompt>"` (optional `--thinking`, `--yolo`, `--no-session`, `--no-pty`, `--max-time`, `--max-cost` which exits with code `3`).
- **Windows & Orchestrator Quirks**:
  - Always pass `--no-pty` on Windows to prevent console windows from flashing.
  - Non-TTY `stdin` is read to EOF automatically (close stdin when not piping; do not pass `-`).
  - Place `--config` / `--cwd` after non-launch subcommands or use `PI_CONFIG_FILES`.

---

## 7. Kimi Code (`cli:kimi` / `@moonshot-ai/kimi-code`)

- **Model Discovery**:
  - Primary CLI: `kimi provider list --json` (configured providers & `.models | keys`) and `kimi provider catalog list --json`.
  - Managed OAuth models (provisioned by `kimi login`, e.g. `kimi-code/k3`, `kimi-code/kimi-for-coding`) live in `~/.kimi-code/config.toml` (legacy: `~/.kimi/config.toml`).
- **Headless Execution**:
  - `kimi -p "<prompt>" -m <alias> --output-format stream-json` (subprocess `cwd`; `--add-dir` for extra directories).
- **Windows & Orchestrator Quirks**:
  - Print mode (`-p`) auto-approves implicitly; **never** combine `--yolo` / `--auto` / `--plan` with `-p` (startup rejects it).
  - Windows `Bash` tool requires Git for Windows Bash (`KIMI_SHELL_PATH`).
  - Set `KIMI_CODE_BACKGROUND_PRINT_BACKGROUND_MODE=exit` to prevent `-p` from hanging on background tasks.

---

## 8. GitHub Copilot CLI (`cli:copilot` / `@github/copilot`)

- **Model Discovery**:
  - No `copilot models` subcommand.
  - Primary: parse multi-line `--model <model> ... (choices: ...)` from `copilot --help`.
  - BYOK providers/models: `~/.copilot/providers.json` (`$COPILOT_PROVIDERS_CONFIG`), referenced as `<provider>/<model-id>`.
- **Headless Execution**:
  - `copilot -p "<prompt>" --model <id> --allow-all-tools --stream off` (newer versions also support `-C <dir>`, `--allow-all`, `--no-ask-user`, `--no-auto-update`, `--output-format=json -s`).
- **Windows & Orchestrator Quirks**:
  - Avoid auto-update drift with `--no-auto-update` / `COPILOT_AUTO_UPDATE=false`.
  - On Windows npm installs (`copilot.cmd`), prefer native `.exe` or piped `stdin` for complex multiline prompts to avoid `cmd.exe` quote mangling.
