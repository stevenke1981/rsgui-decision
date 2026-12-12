# rsgui-decision 優化改善計畫（Optimization & Improvement Plan）

版本：1.0  
日期：2026-11-16  
對應規格：[SPEC.md](../SPEC.md)（v2.0）  
驗證現況：[verification.md](team/verification.md)

本文件彙整針對 `rsgui-decision` 專案進行程式碼深度審計與實機操作（`flow.google.com` Web E2E 與 Windows Fixture 診斷）所發現的 **7 大核心瓶頸**，以及分三階段執行的 **優化改善路線圖**。

---

## 1. 現況診斷：7 大核心瓶頸（結合實機操作與原始碼證據）

| 編號 | 痛點分類 | 實機／原始碼具體現象 | 根因定位（檔案與行號） |
| :--- | :--- | :--- | :--- |
| **I-1** | **跨回合失焦與 `activate: true` 重繪衝突** | 實機操作於 `schedule` 等待或跨回合呼叫 `decision_select`／`decision_observe` 時，易回報 `permission denied: target window lost foreground focus`，必須額外補一次 `window_control {action: "activate"}` 或 `capture` 往返；若在 `decision_select` 開啟 `activate: true`，背景視窗喚起後 `30–120 ms` 內的焦點框、游標與 `:hover` 重繪又會觸發 `observed pixels/display changed; observe again`。 | `examples/support/mcp_tools.rs#L397-L452`：`acquire_capture_proof` 在呼叫 `window.activate()?` 後於 `0 ms` 立即截圖，未等待視窗重繪穩定；且 `decision_observe` 缺少失焦自動恢復選項。 |
| **I-2** | **實機點擊之游標微幅漂移（Pointer Readback Failure）** | `README.md#L3-L4` 與 `docs/team/verification.md#L17-L50` 記錄實機測試於 `0 ms` 抵達目標座標後，`100 ms` 內因游標位置變動而中止點擊。 | `examples/support/mcp_tools.rs#L193-L221`：`send_pointer_at` 先呼叫 `move_cursor_and_wait` 移動游標，接著執行 `post_move`（在嚴格模式下含 `capture_region` 螢幕擷取，耗時約 `15–60 ms`），最後才比對 `gui.position()? != point`。截圖期間實體滑鼠感測器 `1 px` 微震動即直接觸發失敗。 |
| **I-3** | **多候選遠端決策缺乏視覺標記（Set-of-Mark）與局部裁切** | 遠端決策將螢幕縮圖至最長邊 `1280 px`（`examples/support/mcp_tools.rs#L71-L121`），且為防止模型捏造座標，Prompt 不含 `(x, y)` 座標，僅仰賴文字描述。當畫面上有多個緊鄰或小型按鈕時，縮圖細節流失易觸發 `GEMINI_LOW_CONFIDENCE` 或 `noul > 0.22` 退回 `observe`。 | `examples/support/mcp_decision.rs#L679-L716`：`evaluate_proof` 已掌握每個候選的 `(x, y)`，但未在送往 Gemini 的推論副本影像上繪製候選編號標註（Set-of-Mark, SoM）或提供局部放大視窗。 |
| **I-4** | **`WaitPolicy` 僅支援「全視窗靜止」，不支援「等待生成／局部區域變化」** | 在 `flow.google.com` 送出生成提示詞後，`WaitPolicy` 最大僅支援 `5000 ms`（`examples/support/mcp_decision.rs#L115`）且比對整個視窗像素；生成進度條（如 `6%`）動畫會使 `wait_for_frame` 固定超時並回傳 `outcome: "timeout"`，迫使 Agent 改以宿主 `schedule` 等待。 | `examples/support/mcp_decision.rs#L1443-L1495`：`wait_for_frame` 缺乏 `watch_region`（局部 ROI 監控）與 `mode: "change_then_settle"`（先偵測開始變化、再等待渲染穩定）機制。 |
| **I-5** | **中文／注音 IME 干擾與 `follow_up` 步進控制受限** | 繁體中文 Windows 若啟用注音 IME，`type_text` 經由 `Enigo::text` 送出全形標點（`，`、`、`）時容易觸發瀏覽器組字底線（preedit）造成吃字或亂序；清除既有文字加上輸入往往需要佔用多個 `follow_up` 槽位。 | `examples/support/mcp_tools.rs#L756-L773` 與 `examples/support/mcp_decision.rs#L161-L192`：未提供步進內 `clear_first` 旗標與焦點確認／IME 安全輸入路徑。 |
| **I-6** | **規格書嚴重滯後（`SPEC.md` 停留在 v1.0 `autogui-rs`）** | 原專案根目錄 `SPEC.md`（2026-09-26 版）與上游 `rsautogui/SPEC.md` 相同，內容仍寫「禁止新增 network dependency」、「僅主螢幕」，尚未記載 `rsgui-decision-core`、20 個 MCP 工具與按需載入 DLL 架構；`docs/team/verification.md#L12` 亦仍寫 `19 tools`。 | 專案演進為 `rsgui-decision` 時僅更新 `README.md` 與 `docs/decision-integration.md`，未同步修訂 `SPEC.md` v2.0。 |
| **I-7** | **MCP 伺服器原始碼放置於 `examples/support/`** | `mcp.rs`、`mcp_tools.rs`、`mcp_decision.rs`、`mcp_input.rs` 皆位於 `examples/support/`，並由 `runtime/src/lib.rs` 與 `examples/app_control.rs` 透過 `#[path = ...]` 重複編譯。 | 缺乏獨立的 Workspace crate（如 `mcp/` 或整合入 `runtime/`），不利於模組邊界封裝與縮減編譯時間。 |

---

## 2. 分階段優化改善路線圖（Phased Roadmap）

```mermaid
flowchart LR
    P0["Phase 0：核心穩定性與失焦/游標修復<br/>(Focus Settle + Pointer Atomic Click)"] --> P1["Phase 1：決策精準度與等待能力升級<br/>(SoM 視覺標註 + ROI Wait + IME 安全輸入)"]
    P1 --> P2["Phase 2：架構重構與規格/測試同步<br/>(Workspace 模組化 + SPEC v2.0 + Live 驗收)"]
```

### Phase 0：核心穩定性與失焦／游標修復（優先級 P0）

1. **`acquire_capture_proof` 智慧前景喚起與重繪穩定（Smart Foreground & Repaint Settle）**
   - **目標檔案**：`examples/support/mcp_tools.rs`、`examples/support/mcp_decision.rs`
   - **具體作法**：
     - 當 `activate: true` 且目標視窗原本非前景（`!window.is_active()? || window.is_minimized()?`）時，於 `window.activate()?` 後執行短暫的重繪穩定迴圈（每 `20 ms` 採樣，連續 2 幀滿足 `allow_caret_drift` 即視為穩定，總上限 `activate_settle_ms` 預設 `150 ms`），再建立 `CaptureProof` 基準幀；若原本已在前景，則跳過等待（`0 ms` 開銷）。
     - 在 `decision_observe` 新增選填 `ensure_foreground?: bool`（預設 `false`），並允許 `decision_select` 於跨回合喚醒時支援前景安全恢復，消除 `target window lost foreground focus` 造成的額外往返。
2. **修復實機點擊之游標微漂移與截圖時間差（Pointer Arrival & Post-Move Ordering）**
   - **目標檔案**：`examples/support/mcp_tools.rs`（`send_pointer_at`）、`examples/app_control.rs`（`move_cursor_and_wait`）
   - **具體作法**：
     - 在 `send_pointer_at` 流程中，於 `pre_move` 完成 32×32 patch 驗證後移動游標；當 `allow_hover: true` 時，`post_move` 僅執行極快的 Win32 `verify_geometry`（`< 0.2 ms`，不觸發慢速區域截圖），隨即確認游標位置並執行 `click()`。
     - 當 `allow_hover: false`（嚴格模式）需在 `post_move` 執行 `capture_region` 時，若截圖期間發生 `<= 1 px` 非 fail-safe 角落的感測器微震動，允許在確認視窗邊界與 32×32 像素皆未變動後補一次 `< 1 ms` 的座標對齊再點擊，並完成 `live_app_control` 實機驗收。

### Phase 1：決策精準度與等待／輸入能力升級（優先級 P1）

1. **多候選推論影像之 Set-of-Mark (SoM) 視覺標註**
   - **目標檔案**：`examples/support/mcp_tools.rs`（`encode_decision_png_base64`）、`examples/support/mcp_decision.rs`（`evaluate_proof`）
   - **具體作法**：
     - 在進入多候選 `SelectPlan::SlowEvaluate` 或 `decision_evaluate`（候選數 `>= 2`）時，於縮圖後的**推論專用 RGB 緩衝區**（嚴禁改動 `CaptureProof.frame` 原始幀）上，針對每個具備座標 `(x, y)` 的候選繪製高對比外框與編號標籤 `[1]`、`[2]`，並於傳遞給 Gemini Decision 1 的 `candidate.description` 前綴自動附加 `[Marker #1]`。
     - 此設計維持「模型只能回傳既定 `candidate.id`、不能生成座標」的安全不變量，同時大幅降低多按鈕場景的 `noul` 模糊度與誤選率。
2. **擴充 `WaitPolicy`：支援局部監控區域（`watch_region`）與雙階段等待（`change_then_settle`）**
   - **目標檔案**：`examples/support/mcp_decision.rs`（`WaitPolicy`、`wait_for_frame`）
   - **具體作法**：
     - 新增選填 `watch_region?: CaptureRect`：僅比對指定子區域的像素變化，避免視窗其他區域的常駐動畫干擾判斷。
     - 新增選填 `mode?: "settle" | "change_then_settle"`：在非同步觸發場景（如按下生成鈕後等待新結果出現）先等待目標區域開始變化，再等待其渲染穩定。
     - 將 `wait.timeout_ms` 上限由 `5000 ms` 擴展至 `15000 ms`，並維持每 `25 ms` 檢查一次 MCP cancellation 與四角 fail-safe。
3. **`follow_up` 文字輸入衛生與 `clear_first` 支援**
   - **目標檔案**：`examples/support/mcp_decision.rs`（`FollowUpAction::TypeText`）
   - **具體作法**：
     - 在 `FollowUpAction::TypeText` 新增選填 `clear_first?: bool`（預設 `false`）。當為 `true` 時，於單一 `follow_up` 步驟內自動執行 `Escape`（取消殘留 IME 組字）→ `Ctrl+A` → `Backspace` → 輸入文字，節省 `follow_up` 8 步配額。
     - 針對全形中文標點或大量多行文本，評估以獨立安全機制（或文件規範的空格／純英文提示詞策略）避開 Windows 注音 IME 組字衝突。

### Phase 2：架構重構與規格／驗證同步（優先級 P2）

1. **Workspace 模組邊界整理**
   - 將 `examples/support/` 內的 `mcp.rs`、`mcp_tools.rs`、`mcp_decision.rs`、`mcp_input.rs`、`session.rs`、`window_command.rs`、`display_command.rs`、`screensaver*.rs` 整理至正式內部共用模組或獨立 Workspace crate，消除 `runtime` 與 `app_control` 間的 `#[path = ...]` 重複編譯。
2. **規格與測試同步驗收**
   - 依 [SPEC.md](../SPEC.md) v2.0 第 6 節驗證矩陣，補齊 `ensure_foreground`、`activate_settle_ms`、`watch_region`、`clear_first` 與 SoM 標註之離線單元測試、MCP Schema 測試與實機 `live_app_control` / `flow.google.com` 端到端驗收記錄。

### Phase 3：Agent 端到端加速（減少 MCP 往返，優先級 P1）

**背景**：agy（Gemini 4 Hydrogen low）每次 MCP 呼叫需 5–30 s 模型回合，往返次數才是主要成本。舊版基準（Flow 生成 1 張圖）：**228.7 s、14 次 MCP 呼叫、2 次 15 s `schedule`**。浪費來源：`session_status`／`decision_status` 預檢、`windows_list {title:"Google Flow"}` 因 Chrome 標題只顯示作用中分頁而回傳 `[]`、重用過期 `capture_id`（`observed pixels/display changed`）、未帶 `activate:true`（`lost foreground focus`）、提示詞輸入至錯誤分頁（Gemini），以及 `schedule` + `decision_observe` 輪詢。

1. **伺服器（並行實作）**：
   - 新增第 21 個工具 `decision_wait`：不送輸入、不喚起視窗，伺服器端阻塞至（`watch_region` 內）畫面變化後穩定或逾時（`timeout_ms` 50..=60000 預設 20000、`stable_ms` 25..=5000 預設 500、`poll_ms` 5..=500 預設 100、`mode` 預設 `change_then_settle`），支援取消，回傳 `outcome`、`changed`、`elapsed_ms`、新 `capture_id` 與 PNG。
   - 等待結果 `changed` 改為精確計算（小範圍 `watch_region` 變化可偵測）；`watch_region` 於送出輸入前驗證；決策路徑輸入移除隱藏的每批 25 ms 暫停。
2. **Skill 指引**：`skills/autogui-control/SKILL.md` 首節「Fast loop (default)」、`references/decision-mcp.md` 新增 Fast Path、`decision_wait` 參考與錯誤→修正表；已安裝之 `flow-image-generator` 改為 3–4 次呼叫食譜（`windows_list {title:"Chrome"}` → 單次 `decision_select`〔`activate:true`、`type_text clear_first`＋點擊送出、`return_image:false`〕→ `decision_wait {timeout_ms:60000, stable_ms:1500}` →〔僅在模糊時〕檢視影像），移除 15 s `schedule`。加入模型門檻（Gemini 4 Hydrogen Medium 以上）與「輸入／送出前確認分頁標題符合任務」強制規則。
3. **量測**：`cargo test --release -p rsgui-agent perf_ -- --ignored --nocapture`。
   - **Phase 3 after: pending live agy run**（TODO：記錄總秒數、MCP 呼叫數與是否仍使用 `schedule`）。
