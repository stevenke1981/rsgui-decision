# Decision MCP & Gemini Decision 1 Runbook

Requires Gemini 4 Hydrogen Medium or higher (or an equivalent/stronger model). At Low effort, stop before any desktop input and ask the user to switch via /model (Effort ≥ medium).

## 0. Fast Path (default; fewest MCP calls)

Each MCP call costs the agent a 5–30 s model turn. Round-trips, not server time, dominate.

- `windows_list` once per task with a broad title (`"Chrome"`). Chrome's window title shows only the **active tab**, so `{title: "Google Flow"}` returns `[]` when another tab is active. Read the returned `title`; re-list only after an error.
- **Before typing or submitting, confirm the target tab/window title matches the task** (e.g. contains `Flow`). If not, put `hotkey ["ctrl","<n>"]` or `["ctrl","tab"]` first in the same `decision_select` `follow_up`.
- `session_status`: skip unless a capture/cursor error occurs. `decision_status`: once per session, only before multi-candidate Gemini use.
- One `decision_select` per step: `activate: true`, `capture_id` omitted, 1 candidate (`fast_path_single`) for a known target, up to 8 `follow_up` inputs, `return_image: false` on intermediate steps.
- Never pass a `capture_id` older than the immediately previous call on a dynamic web page.
- Long async job (image/video generation, upload, page load): call `decision_wait` right after the submitting call. Never use host `schedule`/sleep or repeated `decision_observe`.
- Reuse the `capture_id`/image returned by `decision_wait`/`decision_select` for the next step instead of a separate observe.

Typical web task = 3 calls: `windows_list` → `decision_select` (click field + `type_text clear_first` + click submit, `return_image:false`) → `decision_wait` (inspect returned PNG).

### `decision_wait` reference

```json
{"target":"w1-3","capture_id":"c12","watch_region":{"left":400,"top":120,"width":900,"height":500},
 "mode":"change_then_settle","timeout_ms":60000,"stable_ms":1500,"poll_ms":100,"return_image":true}
```

- Sends **no input**, never activates the window; blocks server-side and honors MCP cancellation.
- `mode`: `"change_then_settle"` (default; wait for the region to change, then be stable `stable_ms`) or `"settle"` (only wait for stability).
- Ranges: `timeout_ms` 50–60000 (default 20000), `stable_ms` 25–5000 (default 500), `poll_ms` 5–500 (default 100).
- `capture_id` (optional): baseline = that capture (pass the one returned by the submitting `decision_select` so a change that already happened is still detected). Omitted: baseline = a fresh frame at call time.
- `watch_region`: image-relative pixels inside the captured frame; restricts change detection to the result area so spinners/carets elsewhere are ignored. Small changes are detected exactly.
- Returns `outcome` (`changed` / `settled` / `timeout`), `changed`, `elapsed_ms`, fresh `capture_id` and PNG (`return_image:false` omits the PNG). Pixel state is not task success: inspect the image.

### Error → fix

| Error / symptom | Cause | Fix |
|---|---|---|
| `observed pixels/display changed; observe again` | Reused a `capture_id` after think time on a dynamic page | Repeat the `decision_select` with `capture_id` omitted |
| `target window lost foreground focus` | Terminal/another app took focus between calls | Repeat with `activate: true` |
| Text went to the wrong tab, `changed:false` | Chrome active tab was not the task page | Check window `title` before typing; switch with `ctrl+<n>`/`ctrl+tab` inside the same `follow_up` |
| `wait.outcome: "timeout"` after submit | Progress animation kept pixels moving | Expected; call `decision_wait` with `watch_region` on the result area |
| `watch_region must lie within captured frame bounds` | Region outside the window image | Use image-relative pixels from the latest returned image; nothing was input |

## 1. Credential & Mode Preflight (`decision_status`)

- Call `decision_status {}` once per session, before relying on multi-candidate Gemini Decision 1 evaluation (`RSGUI_DECISION_MODE` defaults to `auto`). Skip it for single-candidate/template work.
- `autogui-control.exe mcp` / `rsgui-decision.exe` reads **only** its invoking `Process` environment (`GEMINI_API_KEY` prioritized over `GOOGLE_API_KEY`; `.env` files and live Windows Registry changes are not polled). Workspace hooks may detect `User`-scoped keys even while the live MCP process lacks them.
- If `provider_ready` is `false` despite a configured Windows User/System variable:
  - **Preferred (no plaintext on disk)**: Cold-restart the host Agent from a newly launched OS shell/Explorer process that already holds the updated variable (`[bool]$env:GOOGLE_API_KEY`).
  - **Scoped MCP override**: Add `"env": { "GOOGLE_API_KEY": "..." }` under `mcpServers.autogui` in the host MCP config (e.g., `~/.gemini/config/mcp_config.json`) and restart the MCP server. Note that host tools creating `mcp_config.json.backup_*` backups will snapshot plaintext entries.
- If no local loopback sidecar runs on `127.0.0.1:8792`, set `"RSGUI_DECISION_PROBE_SIDECAR": "0"` in `mcpServers.autogui.env` to skip the TCP connect probe on `decision_status`.

## 2. Hybrid `decision_select` Strategy (Web & App UI)

- **Know the exact single target or template**: Always pass 1 candidate (`fast_path_single`) or static `template` paths (`fast_path_template` via `locate_all`) for zero remote calls. Never add dummy/distractor candidates to force Gemini evaluation on an already-known control—the ~1 s remote wait increases pixel-drift aborts on dynamic web pages.
- **Ambiguous multi-candidate selection (Gemini Decision 1 & Set-of-Mark)**: `decision_evaluate` / `decision_select` strips `(x, y)` coordinates from model prompts, sending only the downscaled inference PNG, `goal`, and each candidate's `id` and `description`.
  - **Set-of-Mark (`RSGUI_DECISION_SOM`, default `true`)**: When evaluating `>= 2` candidates with a remote image, high-contrast `[N]` bounding boxes/badges are drawn on the downscaled inference copy (never mutating `CaptureProof` pixels) and point candidate descriptions are prefixed with `[Marker #N]`. Set `RSGUI_DECISION_SOM=0` (or `false`/`off`/`no`) to disable; inspect `set_of_mark` in `decision_status`.
  - Write concrete visual descriptions naming **exact visible text/icon** and **relative position inside its container** (e.g., `"The 'x1' button (leftmost option in the 'x1 x2 x3 x4' count control inside the settings popover)"`). Avoid generic descriptions like `"settings button"`, which trigger `GEMINI_LOW_CONFIDENCE`.

## 3. Dynamic Web Overlays, Focus, Smart Wait & `capture_id` Reuse

- Dynamic web UIs (CSS hover fades, popover animations, post-typing reflows) can exceed `allow_caret_drift` tolerances while inspecting a screenshot, causing `observed pixels/display changed; observe again` on a prior `capture_id`.
- **Switching a background window to foreground cleanly**:
  - `decision_observe`: pass `ensure_foreground: true` (default `false`) to activate a background/minimized window and run a bounded 150 ms repaint-settle loop before capturing.
  - `decision_select` (default): pass `activate: true` with `capture_id` omitted; `activate_settle_ms` (`0..=1000`, default `150`) waits for repaint settle when activating from the background (0 extra wait when already foreground). Only for slow multi-candidate Gemini calls on a background browser, call `window_control {action: "activate"}` or `decision_observe {ensure_foreground: true}` first, then `decision_select {activate: false}`.
- Omit `capture_id` in `decision_select` when acting on dynamic web overlays so an atomic baseline frame is captured immediately before execution.
- **Smart wait (`wait.watch_region`, `wait.mode`, `timeout_ms <= 15000`)**: On `decision_act` / `decision_step` / `decision_select`, `wait.timeout_ms` supports `50..=15000` ms (default `1500`). Use `watch_region: {left, top, width, height}` (in captured frame bounds) to ignore unrelated blinking carets/animations outside the target area, and `mode: "change_then_settle"` (default `"settle"`) to wait for the region/frame to actually change before settling (returns `"changed": bool`, computed exactly so small `watch_region` changes count). `watch_region` is validated before any input is sent. For waits longer than a few seconds, keep this wait short (`timeout_ms` ~1500) and follow with `decision_wait` (up to 60000 ms).
- **Multi-step chaining in 1 roundtrip**: Chain up to 8 `follow_up` steps (`type_text`, `hotkey`, `click`, `scroll`, and live-matched `click_template`) inside `decision_select`, and set `return_image: false` on intermediate steps (keeping `true` on the final verification call) to skip PNG encoding/offload and extra `read_file` vision turns while preserving `capture_id` issuance.
- Clicking outside an open web modal/popover may dismiss the backdrop without focusing an underlying textarea; capture/inspect caret focus after dismissal before running `type_text`.

## 4. Traditional Chinese / CJK IME Input Hygiene (`type_text`)

- Under an active Windows Bopomofo (`注音`) or CJK IME, full-width punctuation (`，` / `、`) inside `type_text` can trigger dotted-underline preedit composition and reorder text at the caret in browser textareas.
- Prefer spaces over `，` / `、` (or use English/punctuation-free Unicode phrases) for web prompt inputs when CJK IME may be active.
- To clear existing text or IME preedit cleanly before typing, set `clear_first: true` on `follow_up` `type_text` (runs `escape` -> `ctrl+a` -> `backspace` before typing) or chain `hotkey ["escape"]` -> `hotkey ["ctrl", "a"]` -> `hotkey ["backspace"]` -> `type_text`, and visually verify CJK text in a returned screenshot before submitting.
