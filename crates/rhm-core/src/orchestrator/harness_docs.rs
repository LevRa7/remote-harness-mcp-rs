//! Verified per-harness orchestration guidance embedded into MCP initialize
//! instructions so orchestrating models route tasks and pass model IDs
//! accurately for every enabled CLI harness.

use crate::orchestrator::config::CliHarnessKind;

/// Return concise orchestrator-wide runtime rules covering `read_only`,
/// `wait_ms`, `max_parallel_runs`, Windows `dsh` Electron invocation, and
/// `git worktree` isolation for parallel write agents.
pub fn orchestrator_runtime_note() -> &'static str {
    "Runtime & parallelism rules: `read_only: true` is natively enforced only on `cli:dsh` \
     (`--permission-mode read-only`) and `cli:codex` (`--sandbox read-only`); non-sandboxed \
     harnesses reject per-task `read_only: true`. Blocking `wait_ms` is capped at `50_000` ms \
     (default `45_000` ms) on both `orchestrator_dispatch` (atomic dispatch+wait) and \
     `orchestrator_jobs` (`wait` / `wait_all` / `wait_any`) under the 60s MCP timeout; \
     `timeout_sec` controls the subprocess kill deadline independently. `max_parallel_runs` is \
     live-editable (1-8) via the Desktop UI or `rhm orchestrator parallel <N>`. For parallel \
     write agents, pass `worktree: true` (with optional `base_ref` and `keep_worktree`) on \
     `orchestrator_dispatch` to isolate each writer in its own `.rhm-worktrees/` Git worktree \
     and inspect/clean up via `orchestrator_jobs` (`worktree_diff`, `worktree_cleanup`, `mark_seen`). \
     Declarative CLI manifests in `harnesses.d/*.toml` can be reloaded via `orchestrator_config` \
     (`reload_manifests`). On Windows Electron `dsh` installs, `rhm-core` launches \
     `DeepSeek Harness.exe` with `ELECTRON_RUN_AS_NODE=1`, `ELECTRON_NO_ATTACH_CONSOLE=1`, and \
     `bin.js` (`DEEPSEEK_API_KEY` for DeepSeek models; `OPENCODE_API_KEY` auto-bridged for \
     `opencode-go/*`)."
}

/// Return a concise one-paragraph operational guide for a specific built-in
/// CLI harness (model ID format, execution semantics, and key quirks).
pub fn harness_usage_note(kind: CliHarnessKind) -> &'static str {
    match kind {
        CliHarnessKind::OpenCode => {
            "OpenCode (`cli:opencode`): use `provider/model` IDs (e.g. `google/gemini-3.1-pro`, \
             `opencode-go/kimi-k3`; v2 also supports `#variant` reasoning suffix). Runs via \
             `opencode run -m <model> --format json` with `PWD` pinned to workspace. Model list \
             comes from `opencode models` + `~/.cache/opencode/models.json` for authenticated \
             providers (`auth.json` + `opencode.json`). Non-sandboxed: rejects per-task \
             `read_only: true` (use `git worktree` isolation for parallel writes)."
        }
        CliHarnessKind::Dsh => {
            "DeepSeek Harness (`cli:dsh`): pass `deepseek-flash` / `deepseek-v4-pro` / \
             `deepseek-chat` / `deepseek-reasoner` or `provider/model` (e.g. \
             `opencode-go/deepseek-v4.1-flash`, `opencode-go/kimi-k3`). Runs via \
             `dsh --profile headless --patch <overlay.yml> --json --permission-mode <preset> \
             --approval-policy never -` (stdin prompt) and natively supports `read_only: true` \
             (`--permission-mode read-only`). On Windows Electron installs, launches with \
             `ELECTRON_RUN_AS_NODE=1` + `ELECTRON_NO_ATTACH_CONSOLE=1` + `bin.js`. Headless \
             disables GUI credentials by default, so native DeepSeek models require \
             `DEEPSEEK_API_KEY` while `opencode-go/*` uses `OPENCODE_API_KEY` (auto-bridged). \
             Model catalog is read from `dsh --dump-config` + bundled `@earendil-works/pi-ai` \
             provider data."
        }
        CliHarnessKind::Agy => {
            "Antigravity (`cli:agy`): pass exact model slug from `agy models` (e.g. \
             `gemini-4-hydrogen-high`). Runs via `agy -p <prompt> --model <slug> --mode auto \
             --dangerously-skip-permissions --add-dir <cwd> --output-format stream-json`. \
             `--dangerously-skip-permissions` auto-approves headless tool calls and `--add-dir` \
             trusts isolated `.rhm-worktrees/...` workspace roots. Always check both exit code \
             and stream status because denied tool calls can soft-fail with exit 0; runs whose \
             tool mutations were all denied are surfaced as errors. Non-sandboxed: rejects \
             per-task `read_only: true`."
        }
        CliHarnessKind::Codex => {
            "OpenAI Codex CLI (`cli:codex`): pass model ID from `codex debug models` (e.g. \
             `gpt-6.2-sol`, `gpt-6.2-astra`). Runs via `codex exec --cd <cwd> -m <model> \
             --sandbox <read-only|workspace-write> -a never -` (prompt via stdin; `--full-auto` \
             is removed) and natively supports `read_only: true` (`--sandbox read-only`). \
             Outside Git repos requires `--skip-git-repo-check`."
        }
        CliHarnessKind::ClaudeCode => {
            "Claude Code (`cli:claude`): pass aliases (`sonnet`, `opus`, `haiku`, `opusplan`) or \
             full Anthropic/Bedrock/Vertex model IDs. Runs via `claude -p <prompt> --model <id> \
             --output-format json` in subprocess `cwd`. No `claude models` subcommand; defaults \
             come from `~/.claude/settings.json` + official aliases. Non-sandboxed: rejects \
             per-task `read_only: true`."
        }
        CliHarnessKind::Omp => {
            "Oh My Pi (`cli:omp`): pass `provider/id` or role selector from `omp models --json`. \
             Runs via `omp --cwd <cwd> -p --mode json --model <id> <prompt>` (automatically adds \
             `--no-pty` on Windows to prevent console window flashes). Always close stdin when \
             not piping (non-TTY stdin auto-reads to EOF). Non-sandboxed: rejects per-task \
             `read_only: true`."
        }
        CliHarnessKind::Kimi => {
            "Kimi Code (`cli:kimi`): pass model alias from `kimi provider list --json` or \
             `~/.kimi-code/config.toml` (e.g. `kimi-code/k3`, `kimi-code/kimi-for-coding`). \
             Runs via `kimi -p <prompt> -m <alias>`. Print mode auto-approves (`--yolo` is \
             rejected with `-p`); Windows Bash tool requires Git Bash (`KIMI_SHELL_PATH`). \
             Non-sandboxed: rejects per-task `read_only: true`."
        }
        CliHarnessKind::Copilot => {
            "GitHub Copilot CLI (`cli:copilot`): pass built-in model ID from `copilot --help` \
             (e.g. `claude-sonnet-5.5`, `gpt-5.1-codex`) or BYOK `provider/model` from \
             `~/.copilot/providers.json`. Runs via `copilot -p <prompt> --model <id> \
             --allow-all-tools --no-auto-update --stream off` (`--no-auto-update` prevents \
             version drift). Non-sandboxed: rejects per-task `read_only: true`."
        }
        CliHarnessKind::Custom => {
            "Custom CLI harness: invokes user-defined `command` + `args_template` with \
             `{{model}}`, `{{workspace}}`, and `{{prompt}}` placeholders. Non-sandboxed: rejects \
             per-task `read_only: true`."
        }
    }
}
