# GUI Agent Specification (`gui_agent`)

**Status:** Draft / Planned  
**Date:** 2026-12-23  
**Scope:** `rhm-core`, `rhm-node`, `rhm-desktop` (and Web Dashboard)

## 1. Goal & Motivation

Traditional MCP desktop control (`screen_capture` -> `read_media` -> cloud LLM -> `desktop_input`) incurs 5–15 seconds per click because every action requires a full cloud round-trip.

To achieve near real-time computer use (similar in feel to OpenAI Skydive) within an MCP architecture without streaming raw desktop video to a cloud model, **GUI Agent** splits responsibilities into two layers:
- **Planner (Main MCP Agent):** sends a high-level visual sub-task in a single MCP tool call (`gui_agent`).
- **Local Fast Actor (inside `rhm-node`):** runs a tight local perception-action loop using either a one-click downloaded local Hugging Face VLM/grounding model (`llama-server`) or a fast OpenAI-compatible Vision API endpoint.

Both local and remote backends share a single **OpenAI-compatible `/v1/chat/completions` (vision)** interface — zero Python, conda, or Docker dependencies on the host.

---

## 2. UI / UX (`rhm-desktop` & Web Dashboard)

Add a **GUI Agent** section to the sidebar with an **Enabled / Disabled** toggle and two backend tabs:

### 2.1 Local (Hugging Face)
- **Hardware Banner (auto-detected):** displays host RAM, GPU/backend (Vulkan / CUDA / Metal / CPU), and free disk space.
- **Curated Model Dropdown:** lists recommended GGUF vision/grounding models from a built-in (and refreshable) JSON catalog, plus a custom Hugging Face repo input (`org/repo:QUANT`).
- **Per-Model Resource Badges:**
  - Disk footprint (`.gguf` + `mmproj.gguf`)
  - Peak RAM/VRAM usage
  - Hardware fit indicator (`Fits comfortably` / `Tight` / `Insufficient RAM`)
  - Role tag (`Fast grounding` / `Full GUI agent`)
- **One-Click "Download & Activate" Flow:**
  1. Auto-downloads the matching prebuilt `llama-server` binary (Vulkan / CUDA / Metal / CPU) from `ggml-org/llama.cpp` releases into `<app_data_dir>/runtimes/llama/` if missing.
  2. Downloads `.gguf` + `mmproj.gguf` from Hugging Face with progress bar, HTTP `Range` resume, and size/SHA256 verification into `<app_data_dir>/models/gui-agent/`.
  3. Runs a health & vision smoke-test against `127.0.0.1`.
  4. Persists config, enables the `gui_agent` MCP tool, and emits `notifications/tools/list_changed`.

### 2.2 API (OpenAI-Compatible)
- Fields: `Base URL`, `API Key`, `Model ID`, optional custom headers.
- Shortcut button: **"Import from Orchestrator API"** to reuse already configured endpoints.
- **"Test & Activate"** button: verifies vision support and enables `gui_agent`.

---

## 3. Initial Curated Model Catalog (Reference)

| Model (GGUF + `mmproj`) | Quant | Disk | Peak RAM/VRAM | Best For |
| --- | --- | --- | --- | --- |
| `UI-TARS-1.5-7B` | `Q4_K_M` | ~5.0 GB | ~6–7 GB | Primary all-round GUI agent & grounder |
| `UI-TARS-1.5-7B` | `IQ3_XS` | ~3.5 GB | ~4.5–5 GB | 16 GB RAM laptops with browser/IDE open |
| `Fara-7B` | `Q4_K_M` | ~5.0 GB | ~6–7 GB | Computer-use agent with built-in safety stops |
| Lightweight 2B–4B (`Gemma-4-E2B` / `Qwen2.5-VL-3B`) | `Q4_K_M` | ~2–3 GB | ~3–4 GB | Ultra-fast startup on low-RAM / CPU-only hosts |

### Memory Policy (On-Demand + Idle Unload)
- `llama-server` does **not** stay resident 24/7.
- Starts lazily on the first `gui_agent` call (2–5s warmup).
- Automatically unloads after configurable idle timeout (default: **300 seconds**) and provides a manual **Unload / Stop** button in the UI.

---

## 4. Dynamic MCP Tool Contract (`gui_agent`)

The `gui_agent` tool is **only exposed in `tools/list`** when GUI Agent is configured and enabled. Toggling it sends `notifications/tools/list_changed`.

### Parameters
- `goal` *(string, required)* — Natural-language sub-task (e.g., `"Open Export dialog, pick PNG, and click Save"`).
- `mode` *(enum: `act` | `locate` | `observe`, default `act`)*:
  - `act`: execute the full local perceive-act loop until goal completion or step cap.
  - `locate`: single grounding pass returning `(x, y)` and confidence without clicking.
  - `observe`: summarize current screen/window state.
- `max_steps` *(integer, default `12`, max `30`)* — hard step limit for the local loop.
- `window` *(optional string)* — target window title/filter to focus or crop.
- `confirm_destructive` *(boolean, default `true`)* — pause and return control to the main agent before destructive actions (permanent delete, send message, payment/checkout).

### Return Payload
Compact JSON summary:
- `status`: `completed` | `needs_confirmation` | `aborted_by_user` | `max_steps_reached` | `error`
- `steps_taken`: integer
- `summary`: concise description of actions taken and final state
- `coordinates`: optional `{x, y}` (populated in `locate` mode)
- `screenshot_path`: optional final screenshot path for verification

---

## 5. Fast Local Execution Loop (`rhm-core`)

1. **Hybrid Perception:**
   - Capture fast in-memory frame (DXGI Desktop Duplication on Windows / fast JPEG `max_side=1280`, avoiding disk round-trips).
   - Optionally attach a compact UI Automation (`get_tree`) slice for the active window so native controls can be resolved deterministically.
2. **Pixel-Diff Adaptive Wait:**
   - After each action, poll frame diffs every ~100ms instead of fixed sleeps; proceed as soon as the UI settles (capped at ~1.5s).
3. **Action Batching:**
   - Execute multi-step predictable bursts (`click` -> `type_text` -> `Enter`) in one pass via `desktop_input(action="sequence")`.
4. **Skydive-Style Safety Kill-Switch:**
   - While `gui_agent` is active, any physical mouse movement (>30px) or double `Esc` press immediately aborts the loop and returns `aborted_by_user`.
   - Before destructive actions (when `confirm_destructive=true`), stop and hand back to the main agent with context.

---

## 6. Crate Breakdown

- **`crates/rhm-core/src/gui_agent.rs`**
  - `GuiAgentConfig` (`enabled`, `backend`, `model_id`, `idle_unload_sec`, `max_steps`, `kill_switch`)
  - Curated catalog definitions + hardware compatibility estimator
  - Action/coordinate parser (UI-TARS format + structured JSON fallback)
  - Local loop runner `run_gui_agent()` built on `screen_capture` + `desktop_input`
  - Conditional MCP tool registration (`gui_agent`)
- **`crates/rhm-node/src/gui_runtime.rs`**
  - `llama-server` lifecycle manager (auto-download binary, Hugging Face GGUF+mmproj downloader with progress & resume, healthcheck, idle unload)
  - Control API endpoints (`/api/gui-agent/{status,catalog,download,activate,test,stop}`)
- **`crates/rhm-desktop/src/ui/index.html` & `controller.rs`**
  - **GUI Agent** tab: hardware summary, model dropdown with resource badges, download progress bar, Local/API switcher, runtime status & Stop/Unload controls.
