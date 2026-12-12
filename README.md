# rsgui-decision

目前狀態：Rust 整合、離線測試與 Windows CI 已通過；實機點擊仍有游標位置偏差待定位，
尚未完成整段桌面輸入與流暢度驗收。詳見[驗證狀態](docs/team/verification.md)。

Rust 桌面操作與 Gemini Decision 1 的整合專案。沿用 rsautogui 的原生執行核心，
將 GUI 所需決策契約重寫為 Rust，提供一個常駐 MCP 程序：
**觀察 → 固定候選決策 → 一次操作 → 本機適應等待 → 新截圖**。

`decision_step` 與混合式 `decision_select`（支援 `activate_settle_ms` 前景喚起穩定、本機模板快速路徑、多候選 Gemini Decision 1 + Set-of-Mark `RSGUI_DECISION_SOM` 視覺標註慢速路徑、`WaitPolicy` 最高 `15000 ms`／`watch_region`／`mode: "change_then_settle"`、最多 8 個含 `type_text`〔支援 `clear_first`〕/`hotkey`/`click`/`scroll`/`click_template` 的 `follow_up` 步驟，以及選填 `return_image: false` 省略中間截圖）把觀察、選擇、操作、等待與新畫面合成單次宿主呼叫；MCP 總計提供 21 個工具：保留原有 14 個 rsautogui 工具，加上 7 個決策工具（`decision_observe`、`decision_evaluate`、`decision_act`、`decision_step`、`decision_select`、`decision_status`、`decision_wait`），並保留 `autogui-control` CLI。新工具不接受模型生成的命令或座標，
只執行呼叫者已提供並由伺服器保存的候選。執行前核對視窗、完整畫面與單次憑證。工具 schema 見 `agent/src/mcp_tools.json` 與 `agent/src/decision_tools.json`（發行包內為 `docs/mcp-tools.json` 與 `docs/decision-tools.json`）。

```powershell
cargo build --release --workspace --all-features --locked
.\target\release\rsgui-decision.exe --version
.\target\release\rsgui-decision.exe mcp
```

EXE 與 `autogui_runtime.dll` 必須放在同目錄。預設 `RSGUI_DECISION_MODE=auto`，
只要存在 `GEMINI_API_KEY`（或 `GOOGLE_API_KEY`），即透過內建 `PreferGeminiDecisionHook` 優先於多候選決策呼叫 Google Gemini Decision 1（失敗時安全退回本機 `observe`），同時並偵測選配本機 `gemini-core`／`127.0.0.1:8792` 與提供 Antigravity `.agents/hooks.json` 工作區 Hook。單一候選維持本機確定性動作，設定 `RSGUI_DECISION_MODE=local` 可完全停用網路與金鑰讀取。原六種 coding-agent 決策域並未全部移植。

**Phase 3（Agent 快速路徑）**：新增不送輸入的 `decision_wait`（伺服器端等待畫面／`watch_region` 變化後穩定，`timeout_ms` 最高 `60000`，回傳新 `capture_id` 與 PNG），取代宿主 `schedule` 計時與重複 `decision_observe`；等待的 `changed` 改為精確計算，`watch_region` 於送出輸入前驗證，決策路徑輸入不再有隱藏的每批 25 ms 暫停。Skill 改以「`windows_list` → 單次 `decision_select`（`activate:true`＋`follow_up`）→ `decision_wait`」為預設流程。基準：agy 生成 1 張 Flow 圖 228.7 s／14 次 MCP 呼叫；Phase 3 after: pending live agy run。效能測試：`cargo test --release -p rsgui-agent perf_ -- --ignored --nocapture`。

**模型門檻**：`autogui-control` 與 `flow-image-generator` Skill 要求 Gemini 4 Hydrogen Medium 以上（或同等／更強模型）；Low effort 須在任何桌面輸入前停止並請使用者以 `/model` 切換。

使用方式、成本／影像說明、驗收與升級還原見
[整合指南](docs/decision-integration.md)；來源、版本與授權見
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

## 原生 rsautogui 相容功能

Rust-powered Windows desktop automation for AI agents: image recognition, Win32 app control, an MCP server, and reusable Skills.

rsautogui 提供 Rust 原生桌面自動化，包含畫面辨識、Windows App 控制、MCP 與 Agent Skills。Rust library 的 crate 名稱維持 `autogui`，CLI 維持 `autogui-control`，以保留既有使用方式。

The `autogui` library is independently implemented in Rust and modeled on PyAutoGUI 0.9.x. It provides mouse and keyboard input, fail-safe handling, primary-screen capture, image matching, and Windows window control. This project is not affiliated with PyAutoGUI.

## Windows Agent 套件：按需載入 DLL、MCP、Skills

完整功能保留在 `autogui_runtime.dll`，搭配小型 `autogui-control.exe`。Help、MCP 初始化及工具列舉不載入 DLL；第一次執行控制工具時才載入。原本所有 `image` 預設格式仍保留。Release 同時使用大小最佳化、Thin LTO 與符號移除，辨識核心及 FFT 維持效能最佳化，並保留 unwind 清理。

發行包解壓縮後執行 `install.cmd`，可分別選擇安裝 **Skill** 與 **MCP** 給 Codex、Claude、OpenCode、AGY，也能只安裝程式或自訂 Skill 目錄。安裝器備份既有設定；解除安裝保護後續修改。不要將 EXE 與 DLL 分開移動。

```powershell
git clone https://github.com/stevenke1981/rsgui-decision.git
cd rsgui-decision
cargo build --release --workspace --all-features --locked
.\target\release\autogui-control.exe --help
.\target\release\rsgui-decision.exe mcp
.\scripts\package.ps1 -SkipBuild
```

MCP 提供 21 個工具，涵蓋無人值守就緒檢查、顯示器／視窗列舉、指定顯示器截圖、移動 App、Win32 控制、找圖、點擊、捲動、文字、快捷鍵、螢幕保護程式，以及 7 個 bounded decision 工具（`decision_observe`、`decision_evaluate`、`decision_act`、`decision_step`、`decision_select`、`decision_status`、`decision_wait`）。`capture`（喚起前景）與 `decision_observe`（預設被動擷取不搶焦點，可設 `ensure_foreground: true` 先喚起並穩定視窗）回傳一次性 `capture_id`，可直接使用截圖內座標呼叫 `click_at`／`scroll` 或固定候選決策工具，省去外部裁圖；遠端決策預設以 `RSGUI_DECISION_IMAGE_RESOLUTION=medium`、`RSGUI_DECISION_MAX_IMAGE_DIM=1280` 等比例縮圖並套用 `RSGUI_DECISION_SOM`（預設開啟）於推論副本加上 `[N]` 標註，複用 HTTP Keep-Alive 連線，同時於決策流程預設容忍微小閃爍游標漂移（`allow_caret_drift`）與網頁 `:hover` 變色（`allow_hover`）。Agent 適用操作 Skill 隨包提供；詳見 [安裝、DLL 與 MCP 指南](docs/agent-installation.md) 與 [整合指南](docs/decision-integration.md)。

## 虛擬顯示器

可搭配選配的 Windows IDD 驅動，讓 Windows 建立真正的延伸顯示器，再由 rsautogui 擷取其中的 App 畫面。新增 `display list/capture/move`、MCP `displays_list`／`display_capture`／`window_to_display`，以及 `capture`／`locate`／`click` 的 `--display` 選項。既有命令預設仍使用主螢幕。

```powershell
.\target\release\autogui-control.exe display list
# 裝置名稱請取自上面的實際輸出
.\target\release\autogui-control.exe display capture '\\.\DISPLAY2' virtual.png
```

驅動獨立下載與安裝，不增加主程式依賴；準備工具固定版本、核對 SHA-256 與簽章，預設一個 1920×1080、60 Hz 顯示器。驅動安裝需要系統管理員；虛擬螢幕與實體螢幕共用鍵盤、滑鼠與焦點。詳見 [虛擬顯示器設定與使用](docs/virtual-display.md)。

## 無螢幕／無人值守

只要 Windows 仍有一個已登入、未鎖定、正在繪製的桌面，就能在沒人看螢幕時運作；沒接實體螢幕時，以虛擬顯示器提供輸出。遠端桌面最小化或中斷會停止繪製，可在離開前以 `scripts\rdp-to-console.ps1` 把工作階段移到主控台。

```powershell
.\target\release\autogui-control.exe session status   # 有阻擋項時 exit 1；--json 供腳本／排程
```

MCP 對應唯讀工具 `session_status`。各情境與限制見 [無螢幕／無人值守指南](docs/headless.md)。

## Install

```toml
[dependencies]
autogui = { path = "../rsgui-decision", features = ["opencv"] }
```

The default `os` feature uses Enigo for real input and XCap for screen capture. For deterministic, headless code, construct `AutoGui::with_fake(FakeBackend::new(width, height))`. Building with `default-features = false` also selects the fake backend.

`with_fake` replaces mouse/keyboard/capture only. Window APIs still use Win32 and are not simulated; `app_control` refuses to run without the `os` feature.

Use the path to this checkout. The `opencv` compatibility feature enables normalized cross-correlation matching for `LocateOptions::confidence`; the implementation uses pure Rust FFT and integer integral images and does not require a system OpenCV installation. Every accepted FFT candidate is verified directly.

## 畫面辨識與 App 控制

完整操作方式見 [繁體中文指南](docs/recognition-app-control.md)。Windows 範例提供指定視窗的截圖、找圖、點擊與文字輸入；標題或圖像符合多個目標時會回報錯誤。

```powershell
cargo build --release -p rsgui-agent --features opencv --example app_control
.\target\release\examples\app_control.exe list
.\target\release\examples\app_control.exe capture "目標視窗標題" window.png
.\target\release\examples\app_control.exe locate "目標視窗標題" button.png 0.95 5
.\target\release\examples\app_control.exe click "目標視窗標題" button.png 0.95 5
```

`capture`、`locate`、`click`、`type` 會啟用目標視窗；`click` 與 `type` 會送出真實輸入。需要 Windows、`os` feature，以及已解除鎖定的互動桌面。`Screen-saver`／鎖定桌面造成的游標存取拒絕會回傳 `PermissionDenied`。

## 螢幕保護程式

```powershell
.\target\release\examples\app_control.exe screensaver status
.\target\release\examples\app_control.exe screensaver stop
.\target\release\examples\app_control.exe screensaver pause 900
# 在另一個終端提早還原，或復原異常結束的暫停：
.\target\release\examples\app_control.exe screensaver resume
```

`pause` 可設定 1–86400 秒，預設 15 分鐘；等待期間可按 Ctrl+C 還原。原設定會先保存以便異常結束後復原。`stop` 只停止目前的保護程式，Windows 鎖定仍需登入。完整行為、復原路徑與限制見 [螢幕保護程式指南](docs/screensaver.md)。

## Cheat sheet

This example only reads the screen and pointer. Uncomment an action after choosing its target and deciding that the real input is intended.

```rust
use std::time::Duration;
use autogui::{tweens, AutoGui, LocateOptions};

fn main() -> autogui::Result<()> {
    let mut gui = AutoGui::new()?;
    let size = gui.size()?;
    let position = gui.position()?;
    println!("screen: {}x{} at {:?}", size.width, size.height, position);
    println!("on screen: {}", gui.on_screen(position.x, position.y)?);

    // Input and window mutations affect the real desktop:
    // gui.move_to(100, 150, Duration::from_millis(500), tweens::ease_in_out_quad)?;
    // gui.click()?;
    // gui.write("Hello", Duration::from_millis(50))?;
    // gui.hotkey(&["ctrl", "c"])?;

    let options = LocateOptions::default();
    // let button = gui.locate_center_on_screen("button.png", &options)?;
    // gui.click_xy(button.x, button.y)?;
    // let windows = gui.get_windows_with_title("Notepad")?;
    // windows[0].resize_to(800, 600)?;
    let _ = (tweens::linear, options, Duration::ZERO);
    Ok(())
}
```

**Fail-safe is on by default.** Mutating and screen-search calls check the configured primary-monitor corners before and after work, and during long searches, drags, repeated inputs and input intervals. Move the cursor to a corner to interrupt. New actions stop; key/button releases still run so input does not remain held. Every public mutating call also observes `Settings::pause`.

## Capabilities

| Capability | Windows | macOS | Linux |
|---|---|---|---|
| Mouse and keyboard (`os`) | Enigo | Enigo; Accessibility permission may be required | Enigo; X11 supported, Wayland depends on compositor permissions |
| Screenshot and image locate | XCap, PNG/JPEG/BMP/PPM files | XCap | XCap; Wayland capture support depends on the desktop portal |
| Window control | Win32 | `UnsupportedPlatform` | `UnsupportedPlatform` |

Windows coordinate operations temporarily use a per-monitor DPI-aware thread context and restore the caller's context afterward; they do not change process-wide DPI settings. This path requires Windows 10 1703 or newer. Window activation restores minimized windows and confirms foreground ownership. Show/move/resize requests use asynchronous dispatch and verify the resulting state; application size constraints can cause an error. `close()` posts a close request, which a target app can veto with a save dialog.

`AutoGui::new()` connects to the real desktop. Unit tests should use `with_fake`. The `spiral_drag` example moves the real cursor and is kept separate from the read-only `cheat_sheet` example.

## Tests

```bash
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

The ignored live smoke test only reads the desktop and writes a temporary screenshot:

```powershell
$env:AUTOGUI_LIVE = "1"
cargo test --test live_smoke -- --ignored
```

The native app-control test creates and closes its own fixture window, verifies a real button-click receipt and Unicode text, and restores the previous pointer/focus where possible:

```powershell
cargo build --features opencv --example app_control
$env:AUTOGUI_LIVE = "1"
$env:AUTOGUI_CONTROL_EXE = (Resolve-Path .\target\debug\examples\app_control.exe).Path
cargo test --all-features --test live_app_control -- --ignored --nocapture
```

## Recognition performance

Measured on this Windows development machine with deterministic synthetic RGB images; capture, I/O and `Settings::pause` are excluded. These are benchmarks, not latency guarantees for arbitrary screens.

| Search | Image / template | Build | Measured time |
|---|---|---|---|
| Previous confidence implementation | 320×180 / 32×16 | Debug | 1967.63 ms |
| Current confidence implementation | 320×180 / 32×16 | Debug | 264.57 ms |
| Current exact matching | 1920×1080 / 80×40 | Release | 3.97 ms |
| Current confidence matching | 1920×1080 / 80×40 | Release | 307.65 ms |

Reproduce with `cargo run --release --features opencv --example recognition_bench -- --full-hd`. Use a window-sized `LocateOptions::region` to reduce capture, search time and FFT memory. The project goals remain <200 ms for 1080p capture and <2 s for exact matching of an ≤80×40 template; capture latency has not been reprofiled for the DLL release; the owned-window screenshot and input workflows have passed on the interactive Windows desktop.

## Differences from PyAutoGUI

- `AutoGui` instances and `Settings` replace process-wide `PAUSE` / `FAILSAFE` variables.
- `Rect` is the main rectangle type; `Box` is a compatibility alias.
- Image misses return `Error::ImageNotFound`; use `try_locate_on_screen` for an optional result. `set_raise_image_not_found(false)` makes locate-all calls return an empty vector on misses.
- `Screenshot` replaces Pillow images. Common raster formats are loaded and saved through the Rust `image` crate.
- Message boxes are out of scope. Window control is available only on Windows.
- OCR is out of scope (explicit multi-monitor virtual-desktop coordinates are supported via display-targeted Windows APIs and tools).

## License

[MIT](LICENSE).
