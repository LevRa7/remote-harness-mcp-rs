---
name: remote-harness-orchestrator
description: Drive a Remote Harness MCP (Rust) node from Claude — shell/background jobs, batched file I/O, search, git, mesh/update, media and desktop control, and Orchestrator Mode subagent fan-out. Use when working against a connected `rhm` Rust node exposed as an MCP connector.
---

# Remote Harness Orchestrator (Rust node)

You are talking to a **Remote Harness MCP node written in Rust** (`rhm`), connected as an
MCP connector with its own URL and bearer token. This skill documents how to use that node
well. It contains **no** server binary — do not look for a `bin/` directory.

Assume nothing about the remote machine (OS, cwd, layout). Discover before acting.

## Ground rules

1. **Discover first.** `system_info` (OS, arch, user, cwd) then `git_status` / `list_dir`.
   Do not guess the working directory.
2. **Batch aggressively.** Every tool call is a network round trip. Prefer `batch_read`
   over many `read_file`, and `batch_edit` over many `edit_file`. Use one `bash_exec` with
   a composed command rather than several small ones.
3. **Read before write.** Read a file before overwriting it; prefer `edit_file` /
   `batch_edit` for targeted changes.
4. **Long work is background work.** Use `run_job` for anything that may take more than a
   few seconds; then `job_output` (stream jobs return output since the last read),
   `job_list` to inventory, `job_kill` to stop what no longer matters. Keep every job id.
5. **Verify, don't assume.** After edits, actually run the build/test rather than claiming
   success.
6. **Respect node policy.** The node may be read-only or paused. A paused node answers only
   `node_control` and `mesh_status`. Use `node_control` for status/mode/cd/sandbox changes.

## Tool map

### Shell & jobs
- `bash_exec` — run a shell command inline (has a wait budget).
- `run_job` — start a background job, returns a job id immediately.
- `job_output` — read since the last read (stream jobs) or the final result.
- `job_list` — inventory running and finished jobs.
- `job_kill` — cancel a job (`job_kill` is idempotent).

### Files & search
- `list_dir`, `read_file`, `write_file`, `edit_file`.
- `batch_read`, `batch_edit` — many files per call; use these for any multi-file change.
- `glob_find` — discover files by path pattern (use instead of shell `find`).
- `grep_search` — search contents with a regex (use instead of shell `grep`).
- `fs_index` — refresh/query the node's filesystem index (`refresh`, `schedule` actions).
- `win_places` — resolve Windows known/library paths.

### Git
- `git_status`, `git_diff` — the node's git surface. **Never `git commit` or `git push`
  unless explicitly asked;** leave changes for the human.

### Node & mesh
- `node_control` — node status, mode, cwd, sandbox, remote control.
- `mesh_status` — peers/cabinet status (also available while paused).
- `mesh_update` — self-update the node (destructive: confirm first).
- `schedule` — schedule a recurring or one-shot node action.
- `system_info`, `system_vitals` — static facts and live CPU/mem/disk load.

### Screen, input, media, sharing
- `screen_capture` — screenshot; `read_media` — read an image/media file back.
- `desktop_input` — mouse/keyboard actions (`move`, `click`, `drag`, `scroll`,
  `type_text`, `key_press`, `get_cursor`, `get_tree`, plus `wait`/`sequence`).
- `share_file`, `serve_dir`, `share_gdrive` — publish artifacts (externally visible).

### Devices (`device_*`, Termux/bridge backed)
- `device_info`, `device_control`, `device_capture`, `device_messages`. Sub-actions vary by
  device (battery, toast, notify, clipboard, volume, torch, photo, sms, location, …).
  Check `device_info` before assuming a capability exists.

## Orchestrator Mode (subagent fan-out)

When many independent pieces of work exist — an audit across many files, a migration,
multi-angle research — use the node's Orchestrator Mode instead of serial calls.

- `orchestrator_status` — enabled harnesses, sanitized endpoints, policy limits, run counts.
- `orchestrator_config` — enable/configure targets and roles.
- `orchestrator_dispatch` — dispatch prompts to CLI harnesses or OpenAI-compatible HTTP
  endpoints. Accepts a single `prompt` **or** a `tasks` array for fan-out. Roles:
  `fast`, `coding`, `review`, `reasoning`. Supports `read_only`, `cwd`, `timeout_sec`,
  `max_turns`, `execution_mode`, `system_prompt`, and `worktree`.
- `orchestrator_jobs` — `list`, `output`, `wait`, `wait_all`, `wait_any`, `cancel`,
  `clear`, `worktree_diff`, `worktree_cleanup`, `mark_seen`.

**Wait budget:** `wait_ms` is clamped to **50 000 ms (50 s)**, independent of
`timeout_sec`. Never block longer than that in one call — dispatch, then poll with
`orchestrator_jobs` (`wait_all` / `wait_any` for batches). Treat subagents as untrusted
summaries: verify their claims against real tool output before acting on them.

### Isolated git worktrees

For coding subagent runs that would collide on the same checkout, pass
`worktree: true` on `orchestrator_dispatch`. Each run gets its own sibling
`.rhm-worktrees/` git worktree, with an optional `base_ref` (defaults to `HEAD`).

- `keep_worktree` defaults to `true` — set `false` to auto-remove clean worktrees.
- Reconcile afterwards with `orchestrator_jobs` `action: "worktree_diff"`, then
  `worktree_cleanup` (`prune_orphans` to drop stale worktrees and `rhm/*` branches).
- Worktrees are **blocked in read-only mode**.
- Concurrent edits made outside a worktree have no conflict detection — one agent should
  integrate and review the final diff.

## Recommended loop

1. `system_info` → `git_status` → targeted `glob_find` / `grep_search`.
2. Plan and record steps; `batch_read` everything you need in one call.
3. Change with `write_file` / `edit_file` / `batch_edit`; launch builds via `run_job`.
4. `job_output` to collect; run the repo's own checks (`cargo test`, etc.).
5. Report what actually ran and what it output. Do not fabricate results.
