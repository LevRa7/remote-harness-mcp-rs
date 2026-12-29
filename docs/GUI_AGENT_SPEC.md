# GUI Agent Specification (`gui_agent` v2)

**Status:** Approved Architecture / Implementation Blueprint  
**Updated:** 2026-12-29  
**Scope:** `rhm-core`, `rhm-node`, `rhm-desktop` (and Web Dashboard)

---

## 1. Goal & Architectural Philosophy

Early desktop GUI agents ran a heavy local VLM on every step, causing 4–10 GB memory spikes, disk exhaustion on `C:`, orphaned runtime processes, and redundant double-planning when the outer MCP client (Gemini / Claude / Codex) is already a frontier multimodal model.

Inspired by late-2026 production Rust/Windows harnesses (`vercel-labs/agent-desktop`, `windows-gui-mcp`, Microsoft `UFO²`, Simular `Agent S3`, `OpenGCUA`, and Anthropic/Gemini Computer Use), `rhm-rust` adopts a **Zero-RAM Accessibility-First + Clean Planner/Grounder Split** architecture:

- **Planner (Outer MCP Client):** Handles task reasoning, recovery, and high-level sequencing.
- **Fast Native Executor (Inside `rhm-node`, 0 MB VLM RAM):** Resolves native controls deterministically via **Windows UI Automation (UIA)** with snapshot-scoped refs, **WinRT OS OCR**, **GDI center-zoom**, and **external zero-occlusion coordinate rulers**.
- **On-Demand Vision Grounder / Local Actor (Optional):** Escalates to **Cloud Vision API** or a resource-guarded **Local GGUF (`llama-server`)** *only* when UIA/OCR cannot resolve the target (custom canvas, games, unlabeled icons, sparse Electron/CEF trees, or 0-diff retries).

Zero Python, Conda, or Docker dependencies on the host.

---

## 2. Three Backend Modes & UI / UX (`rhm-desktop` & Web Dashboard)

The **GUI Agent** sidebar section exposes an **Enabled / Disabled** toggle, a live **Hardware & Storage Banner** (RAM, Commit headroom, GPU/backend, free disk on `C:` and custom storage drive), and **three explicit backend modes**:

### 2.1 Mode 1 — `fast_native` (Zero-RAM, **Default on ≤16 GB RAM hosts**)
- **0 MB VLM RAM, 0 GB model disk footprint, <50 ms native resolution.**
- Runs Tier-0 UIA (skeleton + drill-down snapshots with `@s...:eN` refs) + Tier-1 WinRT OCR + fast GDI center-zoom (`400x260 @ 2.0x`) + external zero-occlusion 4-edge margin ruler.
- Never spawns `llama-server.exe`. When a visual-only target cannot be resolved deterministically, returns a compact screenshot (capped at `1280×720`) with external margin ruler or zoomed crop so the outer multimodal MCP client can ground it directly without double-planning.

### 2.2 Mode 2 — `api` (Cloud Vision API — **Recommended Vision Fallback**)
- **0 MB local RAM, 0 GB local disk**, frontier-level grounding accuracy.
- Fields: `Base URL`, `API Key`, `Model ID`, optional custom headers, and **"Import from Orchestrator API"** shortcut.
- **"Test & Activate"** button verifies vision payload support and enables `gui_agent`.
- Reference late-2026 fast/low-cost Vision tiers (~150K input + 15K output tokens per 100 steps, uncached):
  - Ultra-low-cost: `Claude Haiku 5.5` / `GPT-6 Luna` (~$0.02–$0.03 / 100 steps), `Qwen3-VL-Plus` (~$0.05 / 100 steps), `Gemini 3.1 Flash-Lite` (~$0.06 / 100 steps).
  - High-accuracy native computer-use: `Gemini 3.8 Flash` (3.6 Flash: 83.0% OSWorld; native `computer_use` + `safety_decision`), `Claude Sonnet 5.6` (81.2% OSWorld).

### 2.3 Mode 3 — `local_hf` (Local GGUF — Offline / Privacy)
- Runs prebuilt `llama-server` (`Vulkan` / `CUDA` / `Metal` / `CPU`) with curated Hugging Face GGUF + `mmproj` weights.
- **Configurable Storage Root (`storage_dir`):** Users pick where `models/` and `runtimes/` live (e.g., `D:\rhm-models`), decoupled from `%USERPROFILE%\.config\remote-harness-mcp` so `C:` is never exhausted. Small config (`gui_agent.json`) stays in the config directory; `RHM_GUI_STORAGE_DIR` env override is surfaced explicitly in the UI.
- **Per-Model Resource Badges:** Disk footprint (`GGUF + mmproj`), estimated Peak RAM/Commit (at `-c 4096`), live hardware fit (`Fits comfortably` / `Tight` / `Insufficient RAM`), and role tag (`Fast grounder` / `Full GUI agent`).
- **One-Click "Download & Activate" Flow:**
  1. Pre-flight disk check (`GetDiskFreeSpaceExW` on `storage_dir`) — blocks download if free space < `model_disk_gb + 2.0 GB`.
  2. Auto-downloads matching `llama-server` binary into `<storage_dir>/runtimes/llama/`.
  3. Downloads `.gguf` + `mmproj.gguf` (`Q8_0` preferred to cut RAM/disk ~35–45% vs `F16/BF16`) with HTTP `Range` resume and size/SHA256 check into `<storage_dir>/models/gui-agent/`.
  4. Runs a single-frame health & vision smoke-test against `127.0.0.1`, persists config, and emits `notifications/tools/list_changed`.
- **Advanced Runtime Controls:**
  - `idle_unload_sec`: default **`180` seconds** (previously `300`/`3600`), plus manual **Unload / Stop** button.
  - `context_size`: hard-default **`4096`** (max `8192`) — never model default 128K/256K.
  - `no_mmproj_offload` *(boolean, default `false`)*: keeps vision encoder on CPU to work around AMD Vulkan iGPU `mmproj` numerical/coordinate drift when needed.

---

## 3. Curated Local Model Catalog (Late-2026 Reference)

All recommended models use `[0, 1000]` normalized coordinates (or explicit per-model parser metadata) and `Q8_0` `mmproj` where available.

| Catalog ID | Model (GGUF + `mmproj`) | Grounding / Agent Benchmark | Disk Footprint | Est. Peak RAM/Commit (`-c 4096`) | Target Hardware |
|---|---|---|---|---|---|
| `qwen3-vl-4b-q4km` | `Qwen3-VL-4B-Instruct` (`Q4_K_M` + `mmproj-Q8_0`) | **59.5%** ScreenSpot-Pro *(Instruct > Thinking 49.2%)* | ~3.8 GB | ~5.0–6.5 GB | **Primary 16 GB RAM pick** |
| `holo2-4b-q4km` | `Hcompany/Holo2-4B` (`Q4_K_M`, Apache-2.0) | **57.2%** ScreenSpot-Pro *(independently verified #4 open)* | ~3.5–4.0 GB | ~5.0–6.0 GB | **Primary pure grounder (16 GB)** |
| `qwen3-vl-2b-q4km` | `Qwen3-VL-2B-Instruct` (`Q4_K_M` + `mmproj`) | Lightweight UI / OCR | ~2.3–2.7 GB | ~3.5–4.5 GB | Ultra-light / tight RAM fallback |
| `holo2-8b-q4km` | `Hcompany/Holo2-8B` (`Q4_K_M`, Apache-2.0) | **58.9%** ScreenSpot-Pro *(independently verified #3 open)* | ~5.8–6.5 GB | ~8.0–10.0 GB | 24–32 GB RAM hosts |
| `fara1.5-9b-q4km` | `Microsoft Fara1.5-9B` (`Q4_K_M` + `mmproj-Q8_0`) | **86.6%** WebVoyager, **63.4%** Online-Mind2Web, built-in safety stops | ~6.2–6.8 GB | ~8.5–10.5 GB | 24–32 GB RAM hosts *(prefer 4B once Q4 GGUF verified)* |

**Deprecated / Removed from Default Recommendations:**
- `Qwen2.5-VL-3B / 7B` (29.0% ScreenSpot-Pro for 7B — superseded by `Qwen3-VL-4B` / `Holo2-4B`).
- `UI-TARS-1.5-7B` (49.6% ScreenSpot-Pro; `UI-TARS-desktop` archived Nov 9, 2026; `UI-TARS-2` weights unreleased).
- **Tier-1.5 OmniParser (YOLOv8 + CLIP ONNX):** Demoted to **opt-in / legacy** (39.5% ScreenSpot-Pro vs 57–59.5% for 4B native VLMs, unnecessary ONNX footprint).

---

## 4. Windows Process Lifecycle & Memory Guardrails

### 4.1 Zero-Orphan `llama-server.exe` via Windows Job Objects
On Windows, `llama-server.exe` MUST be spawned atomically inside a Job Object owned by `rhm-node`/`rhm-desktop`:
- Use `CreateJobObjectW` + `SetInformationJobObject` (`JobObjectExtendedLimitInformation`) with **`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`** (`0x2000`) and **without** `BREAKAWAY_OK` / `SILENT_BREAKAWAY_OK`.
- Attach atomically at creation time using `InitializeProcThreadAttributeList` + `UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_JOB_LIST)` + `STARTUPINFOEXW` (`EXTENDED_STARTUPINFO_PRESENT`, `bInheritHandles = FALSE`) — eliminating the `CREATE_SUSPENDED` crash race window.
- On explicit stop or idle unload, call `TerminateJobObject` and wait on the process handle; on unexpected parent crash/kill, Windows automatically terminates `llama-server.exe` when the last job handle closes.

### 4.2 Pre-Flight Commit & Disk Space Guardrails
Before spawning `llama-server.exe` (or downloading weights):
1. Query **system-wide** Windows memory via `K32GetPerformanceInfo` (`PERFORMANCE_INFORMATION`):
   - `avail_commit_bytes = (CommitLimit - CommitTotal) * PageSize`
   - `avail_phys_bytes = PhysicalAvailable * PageSize`
   *(Prefer `K32GetPerformanceInfo` over `GlobalMemoryStatusEx::ullAvailPageFile`, which reflects job-scoped limits rather than system commit headroom.)*
2. Query free disk space via `GetDiskFreeSpaceExW` on both `storage_dir` and the system drive (`C:` for `pagefile.sys` headroom).
3. **Hard Guardrail Policy:**
   - Refuse to spawn `llama-server.exe` if `avail_commit_bytes < model_peak_ram + 1.5 GB` **or** system drive free space `< 2.0 GB`.
   - Surface a structured `INSUFFICIENT_MEMORY_OR_DISK` warning in UI/logs and **automatically fall back** to `fast_native` (or `api` if configured) instead of triggering pagefile thrashing or OOM crashes.

---

## 5. Tiered Perception, DPI Hygiene & Action Safety

### 5.1 Deterministic-First Escalation Ladder
1. **Tier 0 — Windows UI Automation (UIA):**
   - Return **skeleton + drill-down snapshots** (pruning deep static containers to cut Electron/browser tree size by ~78–96%).
   - Assign **snapshot-scoped refs** (`@s<rev>:e<idx>`). Reject clicks against outdated revisions with `STALE_REF` and ambiguous queries with `AMBIGUOUS_TARGET`.
   - Keep UIA refs and pixel coordinates in **strictly separate namespaces**; enforce *"observation must be delivered"* (never act on an unreturned snapshot).
   - Built-in **auto-wait up to 5,000 ms** for target element to become visible, enabled, and position-stable.
2. **Tier 1 — Native OS OCR (WinRT `Windows.Media.Ocr`):**
   - Zero-VLM fallback fused with UIA rects (IoU deduplication: UIA gives semantics/patterns, OCR supplies missing text). Gracefully skip if host lacks an installed Windows OCR language pack.
3. **Tier 2 — Vision Escalation (Exact Triggers Only):**
   - Escalate to Vision (`api` / `local_hf` / outer MCP client crop) **only** when:
     - Active window is an opaque canvas/game or sparse Electron/CEF tree (`<3` interactive UIA nodes on a non-blank window);
     - Target has no UIA/OCR match;
     - **0-diff retry:** a UIA/coordinate action produced zero UIA state diff and zero pixel diff.
   - **External Zero-Occlusion Margin Ruler + GDI Center-Zoom:** Frame returned screenshots with a dark 4-edge physical coordinate ruler (0 UI pixels occluded) and expose one-call `zoom` (`400x260 @ 2.0x` via GDI in ~10–30 ms) without changing the coordinate space. Cap full-screen captures at `1280×720` when sent to VLMs.

### 5.2 Per-Monitor DPI Awareness v2 & UIPI Detection
- Enforce `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` across **all** of: screen capture, virtual-desktop bounds query, `GetPhysicalCursorPos`, and `SendInput` (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`). Eliminates mixed-DPI multi-monitor click drift (~90 px bug on 100%/125%/150% setups) and handles negative virtual-screen coordinates.
- **UIPI / Elevated Window Check:** Before injecting input, inspect target window process integrity level. If the target window is elevated (Admin / UAC / Task Manager) and `rhm-node` runs at medium integrity, fail fast with explicit `ELEVATED_WINDOW_BLOCKED` instead of blind retries.

### 5.3 Action Batching, Concurrency & Kill-Switch
- **Stop-on-First-Failure Batching:** Execute multi-step bursts (`click` -> `type` -> `Enter`) sequentially with lightweight UIA/pixel-diff validation between steps; abort remaining actions on first failure and return exact halt reason (`"Not executed: an earlier action in this batch failed."`).
- **Multi-Session FIFO Desktop Lease:** Read-only tools (`observe`, `locate`, `screen_capture`) run concurrently; mutating actions serialize on a single dedicated HID worker thread with a FIFO lease (`DESKTOP_BUSY` on timeout).
- **Pre-Execution Safety Ladder (`confirm_destructive=true`):** Categorize consequential actions (`FINANCIAL_TRANSACTIONS`, `DATA_MODIFICATION`, `COMMUNICATION_TOOL`, `ACCOUNT_CREATION`, `LEGAL_TERMS`, destructive shell/delete) and return `needs_confirmation` with target-bound context before executing.
- **Physical User Kill-Switch:** Global low-latency **`Esc` hotkey abort (<10 ms)** + physical mouse drift (`>40 px`) / screen-corner `(0, 0)` failsafe immediately cancels active loops, releases the desktop lease, and returns `aborted_by_user`. Any status HUD overlay MUST set `WDA_EXCLUDEFROMCAPTURE` so the agent never reads its own overlay.

---

## 6. Dynamic MCP Tool Contract (`gui_agent`)

The `gui_agent` tool is exposed in `tools/list` whenever GUI Agent is enabled (including `fast_native` mode). Toggling it emits `notifications/tools/list_changed`.

### Parameters
- `goal` *(string, required)* — Natural-language sub-task or target description.
- `mode` *(enum: `act` | `locate` | `observe` | `zoom`, default `act`)*:
  - `observe`: return compact skeleton UIA tree (`@s...:eN` refs) + optional `1280×720` screenshot with external margin ruler and exact physical display/monitor metadata.
  - `locate`: single grounding pass (Tier-0 UIA → Tier-1 OCR → optional Vision) returning `{ref?, x, y, monitor_id, confidence, source_tier}` without clicking.
  - `zoom`: fast GDI `2.0x` crop centered on `(x, y)` with preserved physical coordinate ruler.
  - `act`: execute bounded perceive-act-verify loop (or UIA-only deterministic execution in `fast_native` mode) until goal completion, escalation, or step cap.
- `max_steps` *(integer, default `12`, max `30`)*
- `window` *(optional string)* — target window title/process filter.
- `confirm_destructive` *(boolean, default `true`)*

### Return Payload
Compact JSON:
- `status`: `completed` | `needs_vision_from_planner` | `needs_confirmation` | `aborted_by_user` | `elevated_window_blocked` | `desktop_busy` | `stale_ref` | `max_steps_reached` | `error`
- `steps_taken`: integer
- `backend_used`: `fast_native` | `api` | `local_hf`
- `summary`: concise description of actions taken and verified diff
- `snapshot_rev`: optional UIA snapshot revision ID
- `coordinates`: optional `{x, y, ref?, monitor_id?}`
- `screenshot_path`: optional final screenshot / zoomed crop path

---

## 7. Crate Breakdown & Phased Rollout

### Phase 1 — Reliability, Storage & Catalog (Immediate)
- **`crates/rhm-core/src/gui_agent.rs`**:
  - Add `GuiAgentBackend::FastNative` (default on ≤16 GB RAM), `storage_dir: Option<PathBuf>`, `context_size: u32` (default `4096`), `no_mmproj_offload: bool`, and `DEFAULT_IDLE_UNLOAD_SEC = 180`.
  - Update `curated_model_catalog()` to late-2026 models (`Qwen3-VL-4B-Instruct`, `Holo2-4B`, `Qwen3-VL-2B-Instruct`, `Holo2-8B`, `Fara1.5-9B`); mark `Qwen2.5-VL` / `UI-TARS-1.5-7B` / Tier-1.5 ONNX as legacy/opt-in.
  - Add Windows Job Object launcher (`PROC_THREAD_ATTRIBUTE_JOB_LIST` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) for `llama-server.exe`.
  - Add pre-flight `K32GetPerformanceInfo` (commit + physical RAM) and `GetDiskFreeSpaceExW` guardrails with automatic fallback to `fast_native` / `api`.
- **`crates/rhm-desktop/src/ui/index.html` & `controller.rs`**:
  - 3-mode backend switcher (`Fast Native` / `Cloud API` / `Local GGUF`), storage folder picker (`storage_dir` on `D:` etc.), Commit + Disk health badges, `idle_unload_sec` & `--no-mmproj-offload` controls.

### Phase 2 — Deterministic Windows Perception & Safety
- **`crates/rhm-core/src/desktop_input.rs` & `gui_agent.rs`**:
  - Snapshot-scoped UIA refs (`@s...:eN`), `STALE_REF` checks, skeleton+drill-down pruning, and 5s auto-wait.
  - Per-Monitor DPI Awareness v2 across capture, cursor, and `SendInput`.
  - UIPI integrity check (`ELEVATED_WINDOW_BLOCKED`), FIFO mutating-action lease (`DESKTOP_BUSY`), stop-on-first-failure batching, external zero-occlusion margin ruler + `zoom` mode, and `<10 ms` global `Esc` kill-switch.
