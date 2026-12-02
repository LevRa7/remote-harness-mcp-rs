//! Verified per-harness orchestration guidance embedded into MCP initialize
//! instructions so orchestrating models route tasks and pass model IDs
//! accurately for every enabled CLI harness.

use crate::orchestrator::config::CliHarnessKind;

/// Return a concise one-paragraph operational guide for a specific built-in
/// CLI harness (model ID format, execution semantics, and key quirks).
pub fn harness_usage_note(kind: CliHarnessKind) -> &'static str {
    match kind {
        CliHarnessKind::OpenCode => {
            "OpenCode (`cli:opencode`): use `provider/model` IDs (e.g. `google/gemini-3.1-pro`, \
             `opencode-go/kimi-k3`; v2 also supports `#variant` reasoning suffix). Runs via \
             `opencode run -m <model> --format json` with `PWD` pinned to workspace. Model list \
             comes from `opencode models` + `~/.cache/opencode/models.json` for authenticated \
             providers (`auth.json` + `opencode.json`)."
        }
        CliHarnessKind::Dsh => {
            "DeepSeek Harness (`cli:dsh`): pass `deepseek-flash` / `deepseek-v4-pro` / \
             `deepseek-chat` / `deepseek-reasoner` or `provider/model` (e.g. \
             `opencode-go/deepseek-v4.1-flash`, `opencode-go/kimi-k3`). Runs via \
             `dsh --profile headless --patch <overlay.yml> --permission-mode <preset> \
             --approval-policy never -` (stdin prompt). Headless disables GUI credentials by \
             default, so external providers rely on env keys (auto-bridged for `opencode-go`). \
             Model catalog is read from `dsh --dump-config` + bundled `@earendil-works/pi-ai` \
             provider data."
        }
        CliHarnessKind::Agy => {
            "Antigravity (`cli:agy`): pass exact model slug from `agy models` (e.g. \
             `gemini-4-hydrogen-high`). Runs via `agy -p <prompt> --model <slug> --mode auto \
             --output-format json`. Always check both exit code and JSON status because unapproved \
             tool calls can soft-deny with exit 0."
        }
        CliHarnessKind::Codex => {
            "OpenAI Codex CLI (`cli:codex`): pass model ID from `codex debug models` (e.g. \
             `gpt-6.2-sol`, `gpt-6.2-astra`). Runs via `codex exec --cd <cwd> -m <model> \
             --sandbox <read-only|workspace-write> -a never -` (prompt via stdin; `--full-auto` \
             is removed). Outside Git repos requires `--skip-git-repo-check`."
        }
        CliHarnessKind::ClaudeCode => {
            "Claude Code (`cli:claude`): pass aliases (`sonnet`, `opus`, `haiku`, `opusplan`) or \
             full Anthropic/Bedrock/Vertex model IDs. Runs via `claude -p <prompt> --model <id> \
             --output-format json` in subprocess `cwd`. No `claude models` subcommand; defaults \
             come from `~/.claude/settings.json` + official aliases."
        }
        CliHarnessKind::Omp => {
            "Oh My Pi (`cli:omp`): pass `provider/id` or role selector from `omp models --json`. \
             Runs via `omp --cwd <cwd> -p --mode json --model <id> <prompt>`. Always close stdin \
             when not piping (non-TTY stdin auto-reads to EOF); on Windows prefer `--no-pty`."
        }
        CliHarnessKind::Kimi => {
            "Kimi Code (`cli:kimi`): pass model alias from `kimi provider list --json` or \
             `~/.kimi-code/config.toml` (e.g. `kimi-code/k3`, `kimi-code/kimi-for-coding`). \
             Runs via `kimi -p <prompt> -m <alias>`. Print mode auto-approves (`--yolo` is \
             rejected with `-p`); Windows Bash tool requires Git Bash (`KIMI_SHELL_PATH`)."
        }
        CliHarnessKind::Copilot => {
            "GitHub Copilot CLI (`cli:copilot`): pass built-in model ID from `copilot --help` \
             (e.g. `claude-sonnet-5.5`, `gpt-5.1-codex`) or BYOK `provider/model` from \
             `~/.copilot/providers.json`. Runs via `copilot -p <prompt> --model <id> \
             --allow-all-tools --stream off`."
        }
        CliHarnessKind::Custom => {
            "Custom CLI harness: invokes user-defined `command` + `args_template` with \
             `{{model}}`, `{{workspace}}`, and `{{prompt}}` placeholders."
        }
    }
}
