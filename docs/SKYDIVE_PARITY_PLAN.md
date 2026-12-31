# Skydive-Parity Plan: Speed, On-Screen Annotations & Background Control

**Status:** Implemented (Stages 1–5 completed; live benchmark & optimization active)  
**Created:** 2026-12-31  
**Scope:** `rhm-core`, `rhm-node`, `rhm-desktop`

---

## Goal

Close the three practical gaps between `remote-harness-mcp-rs` (`gui_agent` / `gui_live_navigate`) and real-time desktop copilots (OpenAI Skydive / openSkydive):

1. **Speed** — eliminate synthetic sleeps, redundant screen encoding, and cursor-travel overhead.
2. **On-Screen Annotations (Guide Mode)** — let the agent highlight, circle, and label real UI elements for the human without intercepting clicks or polluting vision capture.
3. **Background Window Control** — operate a target window behind the user's active app without stealing cursor or focus.

---

## Track 1 — Speeding Up Computer Use

### 1.1 UIA Control Patterns (Zero-Cursor Deterministic Actions)
- **Files:** `crates/rhm-core/src/uia_snapshot.rs`, `crates/rhm-core/src/desktop_input.rs`, `crates/rhm-core/src/gui_agent.rs`
- Execute actions directly via Windows `IUIAutomation` COM patterns before falling back to mouse/keyboard synthesis:
  - `InvokePattern` (`UIA_InvokePatternId`) for buttons/links/menu items.
  - `ValuePattern` (`UIA_ValuePatternId`) for instant text input into edit boxes without per-key `SendInput`.
  - `TogglePattern` (`UIA_TogglePatternId`) for checkboxes and toggle switches.
  - `SelectionItemPattern` (`UIA_SelectionItemPatternId`) for tabs/list items/radio buttons.
  - `ExpandCollapsePattern` (`UIA_ExpandCollapsePatternId`) for combo boxes and tree nodes.
- Fall back transparently to physical coordinate click/type when a control does not expose the needed pattern or returns an error.

### 1.2 Event-Driven Settle Instead of Fixed Sleeps
- **Files:** `crates/rhm-core/src/gui_agent.rs`, `crates/rhm-core/src/gui_vision_overlay.rs`
- Replace hardcoded `thread::sleep(Duration::from_millis(240))` after actions in `gui_live_navigate` and `gui_agent` with a fast polling settle loop (`wait_for_screen_settle`):
  - Poll lightweight screen diff (downscaled thumbnail hash / pixel diff) at 25–35 ms intervals.
  - Exit early as soon as a UI change is detected and stabilizes (or hits a short max cap of ~220–260 ms).
- Adaptive FPS in `LiveFrameStreamer`: burst ~4 FPS right after an action (for ~1.2 s), then decay to ~0.8–1 FPS while idle, skipping frame transmission when unchanged.

### 1.3 Fast Capture & Hot Live WebSocket
- **Files:** `crates/rhm-core/src/media.rs`, `crates/rhm-core/src/gui_live_ws.rs`
- Add **DXGI Desktop Duplication** (`IDXGIOutputDuplication`) on Windows with dirty-rect detection and automatic fallback to GDI `BitBlt`.
- **Session pooling** for `gui_live_navigate` (keep the Bidi/Realtime WebSocket warm with `idle_timeout` 60–120 s).
- **Direct `wss://` TLS support** in `gui_live_ws.rs` so cloud Live/Realtime endpoints work without a local HTTP proxy.
- **Speculative micro-batching** in Live mode (`click` + `type` + `enter` in one tool turn with stop-on-first-failure).

---

## Track 2 — On-Screen Annotations (Guide Mode)

### 2.1 Native Click-Through Overlay (`crates/rhm-core/src/gui_hud_overlay.rs`)
- **Windows:** borderless layered window spanning `virtual_desktop_bounds()` with `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`.
- Apply `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so screen capture and live vision streams never see the agent's own annotations.
- Render crisp premultiplied ARGB shapes (circle, box, arrow, callout badge, spotlight dim) via `UpdateLayeredWindow` using `image::RgbaImage`.
- **Follow-up platforms:** macOS (`NSWindow` with `ignoresMouseEvents = true`, `sharingType = .none`), Linux X11 (`XShapeCombineRectangles`).

### 2.2 Element Binding & Auto-Dismiss
- Support targeting by `@s<rev>:e<idx>` UIA ref (resolving live `BoundingRectangle`) or physical coordinates `(x, y, w, h)`.
- Auto-clear on `ttl_ms` expiration (default 10 s), `Esc` kill-switch, or user click inside the highlighted target.

### 2.3 MCP & UI Integration
- Expose `gui_annotate` MCP tool (`op: show | clear | step`, `items: [{kind, ref/rect, label, color, ttl_ms}]`).
- Add an **Allow On-Screen Annotations** toggle and instant **Clear Overlay** button in `crates/rhm-desktop/src/ui/index.html`.

---

## Track 3 — Background Window Control

### 3.1 Per-Window Background Capture (`crates/rhm-core/src/media.rs`)
- Add `window` / `hwnd` / `pid` capture mode using `PrintWindow(hwnd, hdc, PW_RENDERFULLCONTENT)` on Windows (returning explicit `WINDOW_MINIMIZED` if iconic) and `CGWindowListCreateImage` on macOS.

### 3.2 Layered Background Executor (`crates/rhm-core/src/background_input.rs`)
Automatic execution ladder when `background: true`:
1. **UIA Control Patterns** (Win32 / Explorer / XAML / WPF / Settings) — zero focus, zero cursor.
2. **CDP Adapter** (Chromium / Edge / Electron with remote debugging port) — `Page.captureScreenshot`, `Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`.
3. **Win32 Window Messages** (`PostMessageW`: `WM_LBUTTONDOWN`/`UP`, `WM_CHAR`, `WM_KEYDOWN`) for classic Win32 windows without UIA patterns.
4. **Safe Brief Focus** (opt-in `allow_brief_focus: true`): save foreground HWND + cursor, execute atomically, restore immediately; defer with `USER_ACTIVE` if user input is active.

### 3.3 Per-Window Lease & MCP Contract
- Upgrade global desktop lease in `crates/rhm-core/src/gui_safety.rs` to support independent per-window leases for background operations.
- Extend `gui_agent` and `desktop_input` with `background: bool`, `window: string`, `allow_brief_focus: bool`, and return `execution_layer` (`uia_pattern` | `cdp` | `win32_msg` | `brief_focus` | `foreground`).

---

## Rollout Checklist

- [x] **Stage 1:** UIA Control Patterns (`Invoke` / `Value` / `Toggle` / `SelectionItem` / `ExpandCollapse`) + event-driven settle & adaptive/dedup LiveFrameStreamer.
- [x] **Stage 2:** DXGI Desktop Duplication + dirty-rect skip + WS session pooling + `wss://` TLS.
- [x] **Stage 3:** `PrintWindow` background capture + `background: true` (UIA Patterns + Win32 `PostMessage`) + per-window lease.
- [x] **Stage 4:** CDP adapter for background Chromium/Electron windows.
- [x] **Stage 5:** `gui_hud_overlay.rs` (`WDA_EXCLUDEFROMCAPTURE` + click-through) + `gui_annotate` MCP tool + desktop UI toggle.
