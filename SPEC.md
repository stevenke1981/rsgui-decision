# rsgui-decision 與 autogui 整合規格書（Specification）

版本：2.0  
日期：2026-11-16  
專案：`rsgui-decision`（整合原生 `autogui` 執行層 + `rsgui-decision-core` 有界決策核心 + 常駐 MCP 伺服器）  
優化路線圖：[優化改善計畫](docs/optimization-plan.md)  
驗證狀態：[驗證報告](docs/team/verification.md)

本文件為 `rsgui-decision` 專案的唯一行為規格來源。第 1–6 節規範整體架構、安全不變量、`rsgui-decision-core` 決策契約、21 個 MCP 工具與 v2.0 規劃擴充；第 7–15 節保留並更新底層 `autogui` Rust 程式庫之 API 規格。

---

## 1. 目標、設計不變量與非目標（Scope & Invariants）

### 1.1 專案目標

1. **沿用原生執行層**：以 `autogui`（Win32 視窗管理、XCap 多螢幕擷取、Enigo/SendInput 鍵鼠輸入、純 Rust FFT 模板匹配）作為單一序列式執行引擎。
2. **有界代理決策（Bounded GUI Decisions）**：在 Rust 內實作 `rsgui-decision-core`（`decision/` crate），提供 **觀察 → 固定候選決策 → 一次操作 → 本機適應等待 → 新截圖** 閉環。
3. **混合快速／慢速選擇路徑**：透過 `decision_select` 與 `decision_step` 整合本機單一候選快路徑（`fast_path_single`）、本機唯一模板快路徑（`fast_path_template`）、以及 Gemini Decision 1 多候選推論慢路徑，支援最多 8 步 `follow_up` 連續操作。
4. **按需載入與無頭就緒**：Windows 下提供輕量啟動器（`rsgui-decision.exe` / `autogui-control.exe`）與 `autogui_runtime.dll` 分離架構，並支援無人值守檢查（`session_status`）與 IDD 虛擬顯示器。

### 1.2 核心安全不變量（Invariants）

1. **禁止模型生成任意動作或座標**：遠端模型或決策 Hook 僅能從呼叫端預先提交的 `1..=32` 個不可變候選（`Candidate`）中擇一 `candidate.id`，或回傳安全 catch-all（`observe` / `wait` / `stop` / `done`）。
2. **單次憑證與失敗關閉失效（Single-Use Proof & Fail-Closed Invalidation）**：
   - `capture` 與 `decision_observe` 核發有效期限 **60 秒** 的單次 `capture_id`（`c1`, `c2`, ...）。
   - `decision_evaluate` 核發單次 `decision_id`（`d1`, `d2`, ...）。
   - 任何可能改變焦點、視窗狀態、顯示器拓撲或畫面的工具呼叫（除唯讀 `session_status`、`decision_status` 與保留既有截圖的 `decision_evaluate` 外），即便參數驗證失敗，亦**立即清除**尚未使用的 `capture_id` 與 `decision_id`。
   - 任何針對 `click_at`、`scroll`、`decision_act` 的呼叫嘗試（包含參數解碼失敗）均立即消耗該授權，**絕不自動重試已送出或狀態未知的輸入（`automatic_retry: false`）**。
3. **像素穩定不等於語意完成（Visual Stability != Semantic Completion）**：
   - 本機等待迴圈回傳 `outcome: "settled"` 僅代表畫面像素於 `stable_ms` 內未發生超過容差的變動，不代表提交成功、資料已儲存或生成完畢。
4. **主螢幕四角 Fail-Safe 與協作取消（Corner Fail-Safe & Cancellation）**：
   - 即使在 `PauseGuard::zero` 內部快速輪詢與 `follow_up` 連續動作期間，主螢幕四角中斷檢查與 MCP 協作取消皆持續生效。

### 1.3 非目標（Out of Scope）

- 不移植原始 coding-agent 的 skills / retrieval / memory / compression 決策域。
- 不實作任意系統指令執行、強制終止行程（僅提供禮貌性 `WM_CLOSE`）、UI Automation 樹狀爬梳、OCR 或自動繞過鎖定畫面。
- 不做跨視窗/跨帳號之自動認證或憑證擷取（`.env` 不會自動載入）。

---

## 2. 系統架構與 Workspace 結構

### 2.1 Workspace Crates 與模組

```text
rsgui-decision/
  Cargo.toml              // Workspace: root crate `autogui` + members ["runtime", "launcher", "decision", "agent"]
  SPEC.md                 // 本規格書 (v2.0)
  agent/                  // `rsgui-agent`：共用 MCP 協定、有界決策執行層、Session/Display/Window/Screensaver CLI
    src/                  // mcp.rs, mcp_tools.rs, mcp_decision.rs, mcp_input.rs, mcp_som.rs, session.rs 等
    examples/app_control.rs
  decision/               // `rsgui-decision-core`：有界決策核心、模式路由、脫敏、冷卻、Hook API
  runtime/                // `autogui_runtime.dll`：C ABI 邊界與呼叫 `rsgui-agent` 執行期進入點
  launcher/               // 輕量啟動器 `rsgui-decision.exe` / `autogui-control.exe`（僅啟用 `rsgui-agent/mcp`）
  src/                    // `autogui` 原生程式庫：Win32 視窗、XCap 擷取、Enigo/SendInput、FFT 找圖
  docs/
    optimization-plan.md  // 優化改善計畫 (Phase 0–3)
    decision-integration.md
    team/verification.md
  skills/autogui-control/ // Agent 操作 Skill 與 Decision MCP Runbook
```

### 2.2 Launcher / Runtime DLL 邊界規格

```mermaid
flowchart TD
    Host["Agent Host (AGY / Codex / Claude)"] <-->|"stdio JSON-RPC 2.0"| Launcher["rsgui-decision.exe / autogui-control.exe"]
    Launcher -->|"--help / --version / initialize / tools/list / ping<br/>(0 DLL 載入開銷)"| Launcher
    Launcher -->|"首次 tools/call 或控制型 CLI<br/>LoadLibraryW + ABI 檢查"| Runtime["autogui_runtime.dll"]
    Runtime --> Core["rsgui-decision-core (decision/)"]
    Runtime --> AutoGui["autogui (src/)"]
    Core -->|"HTTPS Keep-Alive (PNG <= 1280px, 脫敏描述)"| GeminiAPI["Google Gemini Decision 1<br/>/v1beta/decisions"]
```

- **按需載入**：啟動器本身處理 `--help`、`--version`、MCP `initialize`、`notifications/initialized`、`tools/list` 與 `ping` 時**不載入** `autogui_runtime.dll`；首次進入 `tools/call` 或執行控制型 CLI 時才以 `LoadLibraryW` 載入同目錄 DLL 並驗證 ABI。
- **大小與溢位邊界**：Launcher / Runtime ABI 請求上限 **1 MiB**、回應上限 **20 MiB**；輸入超限回傳結束碼 `2`。
- **Release 最佳化配置**：整體啟用 `opt-level = "s"`、`lto = "thin"`、`strip = "symbols"`、`panic = "unwind"`（維持 `Drop` 清理安全）；`autogui` 與 `rustfft` 維持 `opt-level = 3`。

---

## 3. 決策核心契約（`rsgui-decision-core` Contract）

### 3.1 執行模式與 Hook（`RSGUI_DECISION_MODE`）

`RSGUI_DECISION_MODE` 接受 `local`、`auto`（**預設**）、`gemini`（忽略前後空白與大小寫）：

| 模式 | 憑證讀取 | 單一候選（`Facts::Ready`） | 多候選（`Facts::Unknown`, `2..=32`） | 遠端異常／低信心／超時行為 |
| :--- | :--- | :--- | :--- | :--- |
| `local` | **不讀取**環境金鑰、零網路請求 | 本機確定性回傳 `choose`（`calls: 0`） | 本機回傳 `observe`（`calls: 0`） | 不適用 |
| `auto`（預設） | 優先讀取 `GEMINI_API_KEY`，其次 `GOOGLE_API_KEY` | 本機確定性回傳 `choose`（`calls: 0`） | 有金鑰則由 `PreferGeminiDecisionHook` 優先呼叫 Gemini Decision 1；無金鑰回傳 `observe` | **安全降級為 `observe`**（`source: "auto_fallback"`，附帶 `error_code` 與 `error`） |
| `gemini` | 必須具備有效金鑰，否則回傳 `GEMINI_MISSING_API_KEY` | 本機確定性回傳 `choose`（`calls: 0`） | 強制呼叫 Gemini Decision 1 | **直接回傳錯誤**（不降級） |

- **確定性原則**：即使在 `auto` 或 `gemini` 模式下，單一有效候選（`Facts::Ready`）與 `Facts::Wait` / `Facts::Done` / `Facts::Blocked` 皆以 `calls: 0` 在本機決定（除非自訂 Rust `DecisionHook` 明確設定 `evaluate_ready: true`）。
- **嚴禁靜默回退候選**：遠端失敗、拒絕或信心不足時，無論任何模式皆**禁止**自動選擇第一個候選 `candidates[0]`。`Error::InvalidInput` 與 `Error::Cancelled` 在所有模式下均直接向上拋出。
- **運行時無鎖探索**：工作階段內操作型工具使用 `Engine::from_env_runtime()`，不掃描 `PATH` 與本機 Sidecar 埠；僅唯讀 `decision_status` 透過 `probe_discovery_cached`（10 ms TCP 超時、可由 `RSGUI_DECISION_PROBE_SIDECAR=0` 關閉）探測本機 `gemini-core` CLI 與 `127.0.0.1:8792/health`。

### 3.2 遠端推論影像、視覺標記與解析度規格

- **端點與模型**：固定 `https://generativelanguage.googleapis.com/v1beta/decisions`，模型 `gemini-decision-1`，停用 HTTP Redirect 與自動重試，啟用 HTTP Keep-Alive 連線池（於 `decision_observe` / `decision_evaluate` / `decision_step` / `decision_select` 時於記憶體內預熱 `warm_up_client()`，無實際網路 I/O）。
- **推論縮放（`RSGUI_DECISION_MAX_IMAGE_DIM`）**：
  - 預設 **`1280`**（`0` 停用縮放；有效範圍 `320..=3840`）。
  - 使用 `FilterType::Triangle` 等比例縮放並以 PNG `FilterType::Sub` 快速無損編碼（Base64 上限 `16 MiB` / 解碼上限 `12 MiB`）。
  - `CaptureProof` 始終保留原生實體像素解析度，所有 `(x, y)` 座標皆以原生視窗擷取圖左上角 `(0, 0)` 為準。
- **影像解析度等級（`RSGUI_DECISION_IMAGE_RESOLUTION`）**：支援 `low`、`medium`（**預設**）、`high`、`ultra_high`。
- **座標遮罩與 Set-of-Mark（SoM）標註**：
  - 送往 Gemini 的 JSON Payload 嚴格剝除所有 `(x, y)` 座標欄位，僅傳送 `goal`、影像與每個候選之 `id` 與 `description`。
  - **推論副本 SoM 視覺標註（`RSGUI_DECISION_SOM`，預設 `true`）**：於多候選遠端推論（`candidates.len() >= 2` 且需影像）時，在縮放後的推論專用副本緩衝區上（不改動 `CaptureProof` 原始像素）繪製候選框與編號 `[1]`、`[2]`，並於對應 `candidate.description` 前綴附註 `[Marker #N]`，以提升多按鈕場景的識別信心並降低 `noul` 模糊度；`decision_status` 回報 `set_of_mark` 狀態。

### 3.3 置信度門檻、機密防護與冷卻策略

- **置信度與模糊度檢查**：
  - `minimum_confidence`：允許 `0.5..=1.0`（預設 `0.85`）。
  - `SEMANTIC_THRESHOLD`：`done` / `blocked` 語意判定需 $\ge 0.85$。
  - `MAX_AMBIGUOUS_NOUL`：`noul > 0.22` 時拒絕選擇並觸發 `GEMINI_LOW_CONFIDENCE`。
- **機密脫敏與不可變拒絕**：
  - 送出前自動將 `goal` 與 `candidate.description` 內的 API Key 原文、Bearer Token、PEM 私鑰區塊與常見金鑰前綴（`AIza`、`sk-`、`ghp_` 等）替換為 `[REDACTED]`。
  - 若不可變欄位（`candidate.id`）或影像 Base64 內容包含目前設定的 API Key，立即拒絕為 `INVALID_INPUT`（不送出、不降級）。
- **錯誤碼與冷卻時間（Cooldowns）**：

| 錯誤情境 | 對應 `error_code` | 冷卻時間（Cooldown） | 備註 |
| :--- | :--- | :--- | :--- |
| HTTP 401 / 403 | `GEMINI_AUTH` | **600 秒** | 忽略 `Retry-After` |
| HTTP 429 | `GEMINI_RATE_LIMIT` | 依 `Retry-After` 限制於 **1..=600 秒**（預設 **60 秒**） | 支援整數秒 |
| 請求超時 | `GEMINI_TIMEOUT` | **30 秒** | `RSGUI_DECISION_TIMEOUT_MS` 預設 `1500`（允許 `100..=10000`） |
| 無效輸入／取消 | `INVALID_INPUT` / `CANCELLED` | 無 | 永遠直接回報錯誤 |

---

## 4. MCP 工具完整規格（21 Tools）

MCP 伺服器透過 `stdio` 提供 JSON-RPC 2.0 介面，總計 **21 個工具**（保留 14 個 `autogui` 原生工具 + 新增 7 個 `decision_*` 工具，Phase 3 加入 `decision_wait`）。工具定義檔位於 `examples/support/mcp_tools.json` 與 `examples/support/decision_tools.json`（發行包為 `docs/mcp-tools.json` 與 `docs/decision-tools.json`）。

### 4.1 保留之 14 個原生 `autogui` MCP 工具

| 類別 | 工具名稱 | 核心語意與憑證規則 |
| :--- | :--- | :--- |
| 環境與顯示器 | `session_status`、`displays_list`、`display_capture`、`window_to_display` | 唯讀就緒探測（`session_status` 保留既有憑證）；顯示器列舉/擷取/移動視窗至指定顯示器（含 IDD 虛擬螢幕）。 |
| 視窗管理 | `windows_list`、`window_control` | 列舉視窗並核發連線內有效之 `target`（`w1-0`）；支援 `inspect`/`activate`/`minimize`/`maximize`/`restore`/`hide`/`show`/`move`/`resize`/`close`。 |
| 截圖與辨識 | `capture`、`locate`、`click_image` | `capture` 會強制喚起前景視窗並核發單次 `capture_id`（有效 60 秒）；`locate`/`click_image` 執行檔案模板定位與點擊。 |
| 受檢輸入 | `click_at`、`scroll`、`type_text`、`hotkey` | `click_at`/`scroll` 必須綁定最新 `capture_id` 且通過嚴格 32×32 像素區塊與游標讀回檢查；`type_text` 每批最多 32 Unicode 字元並檢查前景與取消。 |
| 螢幕保護程式 | `screensaver` | 支援 `status`、`pause`（1–86400 秒，依連線租約於斷線時還原）、`resume`、`stop`。 |

### 4.2 新增之 7 個決策 MCP 工具（Decision Tools）

#### 1. `decision_status`
- **輸入**：`{}`（嚴格拒絕未知欄位）。
- **行為**：唯讀檢查 `mode`、`provider_ready`、`provider_model`（`local` 模式下為 `null`）、`image_resolution`、`max_image_dim`、`hook`、`gemini_decision_1` 探索狀態、`evaluations`、`action_attempts`、`pending_decision` 與 `automatic_retries: false`。保留既有 `capture_id` 與 `decision_id`。

#### 2. `decision_observe`
- **輸入**：`{target: string, display?: string, ensure_foreground?: bool /* 預設 false */}`。
- **行為**：
  - 預設被動擷取已處於前景且未最小化的 `target` 視窗（不搶奪其他視窗焦點）。
  - 若 `ensure_foreground: true` 且目標失焦，則先喚起視窗並執行短暫重繪穩定迴圈（上限 `150 ms`）後擷取。
  - 清除既有 `pending_decision`，核發新單次 `capture_id` 與 PNG 影像。

#### 3. `decision_evaluate`
- **輸入**：`{target: string, capture_id: string, goal: string (1..16000), candidates: GuiCandidate[1..32], minimum_confidence?: number (0.5..1.0, default 0.85)}`。
- **候選格式（`GuiCandidate`）**：
  - `id`：`^[a-z][a-z0-9_]{0,63}$`（不可為 `observe` / `wait` / `stop` / `done`）。
  - `description`：`1..2048` 字元（建議含可見文字與容器內相對位置）。
  - `action`：`{"type":"click","x","y"}` | `{"type":"scroll","x","y","clicks","horizontal?"}` | `{"type":"type_text","text"}` | `{"type":"hotkey","keys"}`。
- **行為**：
  - 驗證邊界與候選（啟用內部 `allow_caret_drift: true`：每個候選點周圍 32×32 像素必須完全一致，保護區外容忍 `clamp(total_pixels / 1000, 64, 2500)` 像素之閃爍漂移）。
  - 保留 `capture_id`；若決策為 `choose`，核發單次 `decision_id` 並將唯一當選候選存於伺服器端。

#### 4. `decision_act`
- **輸入**：`{decision_id: string, wait?: WaitPolicy}`。
- **行為**：
  - 立即消耗 `decision_id` 與對應 `CaptureProof`。
  - 再驗證視窗識別、邊界與像素（預設 `allow_caret_drift: true`, `allow_hover: true`；`allow_hover: true` 允許移動游標後網頁 `:hover` 變色而維持幾何與游標讀回檢查）。
  - 執行唯一已存動作，隨後進入本機 `wait_for_frame` 輪詢（預設 `25 -> 50 -> 100 ms` 退避），回傳新截圖與新 `capture_id`。

#### 5. `decision_step`
- **輸入**：`{request: Evaluate, wait?: WaitPolicy}`。
- **行為**：單次呼叫依序執行 `decision_evaluate` 與（僅當 `action == "choose"` 時）`decision_act`，將 `evaluation` 合併於輸出 JSON。

#### 6. `decision_select`（混合快速／慢速選擇與多步執行工具）
- **輸入欄位**：
  - `target: string`、`display?: string`
  - `capture_id?: string`（省略時自動執行被動觀察擷取基準幀）
  - `activate?: bool`（預設 `false`；不可與既有 `capture_id` 並用）
  - `activate_settle_ms?: integer`（`0..=1000`，預設 `150`，當 `activate: true` 且視窗原本非前景時等待重繪穩定之上限毫秒數；不可與 `capture_id` 並用）
  - `goal: string`、`minimum_confidence?: number`
  - `candidates: SelectCandidate[1..32]`：每項含 `id`、`description` 與選填 `action` 及/或 `template: {path, confidence?, exact?, scale?}`。
  - `follow_up?: FollowUpAction[0..8]`：支援 `type_text`（含選填 `clear_first?: bool`）、`hotkey`、`click`、`scroll`、`click_template`（每步 `delay_ms: 0..500`）。
  - `return_image?: bool`（預設 `true`；設為 `false` 時跳過最終回傳截圖的 PNG 編碼與傳輸負荷，仍核發有效 `capture_id`）。
  - `wait?: WaitPolicy`（`timeout_ms: 50..15000` 預設 `1500`、`stable_ms: 25..1000` 預設 `100`、`poll_ms: 5..100` 預設 `25`、`allow_hover: true`、`allow_caret_drift: true`、選填 `watch_region?: CaptureRect` 與 `mode?: "settle" | "change_then_settle"`，並於結果回傳 `"changed": bool`）。
- **三層決策路由規則**：
  1. **`fast_path_single`**：`candidates.len() == 1` 且未提供 `template` 時，**0 次遠端呼叫**直接執行。
  2. **`fast_path_template`**：候選提供本地圖片 `template`，於記憶體內透過 `AutoGui::locate_all` 在基準幀上精確命中唯一有效座標（`valid_centers.len() == 1`）時，**0 次遠端呼叫**直接點擊該中心。
  3. **多候選與未決處理**：
     - 若有 2 個以上有效候選（含模板未唯一命中但具 $\ge 2$ 個具體後備候選），進入 `SlowEvaluate` 呼叫 Gemini Decision 1（`auto` 失敗時安全降級為 `observe`）。
     - 若模板匹配多處（`observe_ambiguous_template`）或無命中且後備不足 2 項（`observe_no_template_match`），不送遠端呼叫，直接回傳 `observe` 與新 `capture_id`。
- **Phase 3 行為**：`wait.watch_region` 於送出任何輸入前即依基準幀邊界驗證（超界直接拒絕、不送輸入）；`changed` 為精確像素比較（小範圍 `watch_region` 變化亦可偵測）；決策路徑輸入不再於每批按鍵後插入隱藏的 25 ms 暫停。

#### 7. `decision_wait`（Phase 3：被動等待工具）
- **輸入**：`{target: string, display?: string, capture_id?: string, watch_region?: CaptureRect, mode?: "change_then_settle" /* 預設 */ | "settle", timeout_ms?: 50..=60000 /* 預設 20000 */, stable_ms?: 25..=5000 /* 預設 500 */, poll_ms?: 5..=500 /* 預設 100 */, return_image?: bool /* 預設 true */}`。
- **行為**：
  - **不送任何輸入、不喚起視窗**；於伺服器端阻塞，直到（`watch_region` 內）畫面先變化再穩定 `stable_ms`（`change_then_settle`），或僅穩定（`settle`），或逾時；每次輪詢檢查 MCP cancellation。
  - 提供 `capture_id` 時以該截圖為基準幀（須為同 `target`、未過期，並消耗之）；省略時以呼叫當下的新幀為基準。
  - 回傳 `outcome`（`changed` / `settled` / `timeout`）、`changed`、`elapsed_ms`、新單次 `capture_id` 與 PNG（`return_image: false` 時省略影像）；像素狀態不代表任務完成。
  - 取代宿主 `schedule` 計時器與重複 `decision_observe` 輪詢。

#### Phase 3：Agent Skill 指引（快速路徑）
- `skills/autogui-control/SKILL.md` 首節為「Fast loop (default)」：每任務一次 `windows_list`（寬鬆標題如 `"Chrome"`，再核對回傳 `title` 是否為正確分頁）、每步一次 `decision_select`（`activate: true`、省略 `capture_id`、單一候選、最多 8 步 `follow_up`、中間步驟 `return_image: false`）、長任務送出後以 `decision_wait` 等待；`capture`/`click_at`/`click_image` 降為 Fallback。
- 輸入或送出前必須確認目標分頁／視窗標題符合任務；Skill 要求 Gemini 4 Hydrogen Medium 以上（Low effort 須於任何桌面輸入前停止）。
- 基準（舊版 agy，Flow 生成 1 張圖）：228.7 s、14 次 MCP 呼叫、2 次 15 s `schedule`。Phase 3 after: pending live agy run。

---

## 5. 實機游標穩定性與輸入衛生規格

1. **游標抵達與點前檢查（Pointer Arrival & Readback）**：
   - 依 `docs/optimization-plan.md` Phase 0 規劃，在 `send_pointer_at`（`agent/src/mcp_tools.rs`）執行 `move_cursor_and_wait` 後：
     - 當 `allow_hover: true`（`decision_*` 預設）時，點前驗證僅執行低延遲 Win32 幾何與前景確認，避免截圖耗時期間產生實體游標漂移誤殺。
     - 當 `allow_hover: false`（嚴格模式）時，若 `post_move` 截圖期間出現非 fail-safe 角落之 `<= 1 px` 微幅偏移且目標 32×32 像素與視窗邊界皆無異動，允許執行單次微秒級座標重對齊後送出點擊；超過 `1 px` 或觸及 fail-safe 角落則嚴格拒絕並回報。
2. **IME 輸入法組字保護（CJK / Bopomofo Hygiene）**：
   - 在開啟 Windows 注音 IME 的瀏覽器輸入框中，`type_text` 應避免使用會觸發組字預編輯的相依控制字元；建議於 `follow_up` 使用 `clear_first: true` 或 `Escape -> Ctrl+A -> Backspace` 清除組字殘留後再輸入。

---

## 6. 驗收標準與測試矩陣（Verification Matrix）

| 測試層級 | 必備命令與覆蓋範圍 | 通過門檻 |
| :--- | :--- | :--- |
| **Rust 單元與離線整合測試** | `cargo test --workspace --all-features --locked` 與 `--no-default-features`；`cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`；`cargo fmt --all -- --check` | 100% 通過、Clippy 零警告；涵蓋 `FakeBackend`、32×32 保護區對比、游標漂移容差、機密脫敏、HTTP 401/403/429/Timeout 冷卻、單次憑證消耗與 `fast_path_*` 路由。 |
| **MCP 協定與封裝測試** | `.\tests\mcp-protocol.ps1`、`.\tests\hooks.ps1`、`.\tests\local-install.ps1` | 驗證 Launcher 未載入 DLL 即完成 `initialize` / `tools/list`（21 個工具）、缺席 DLL 明確錯誤、Antigravity Hook 檢查、SHA-256 校驗與事務性升級／回滾。 |
| **效能測試（Phase 3）** | `cargo test --release -p rsgui-agent perf_ -- --ignored --nocapture` | 量測決策路徑輸入、等待與截圖延遲；結果附於 `docs/optimization-plan.md` Phase 3。 |
| **實機端到端驗收（Live E2E）** | `live_app_control`（Windows Fixture）與實際 Web App（如 `flow.google.com`） | Fixture 通過游標精準抵達、點擊與 Unicode 輸入；`flow.google.com` 實測單目標 + 4 步 `follow_up`（`fast_path_single`）完成圖片生成且 `x1` 數量正確。 |

---

## 7. 底層 `autogui` 程式庫規格（Core Library API & Platform Matrix）

第 7–15 節定義底層 `autogui` crate 的 Rust 公開 API 與平台契約（自 v1.0 規格延續並對齊現行實作）。

### 7.1 平台能力矩陣

| 能力 | Windows | macOS | Linux X11 | Linux Wayland |
| :--- | :--- | :--- | :--- | :--- |
| 滑鼠鍵盤（`os`） | Enigo + checked `SendInput`（含 `MOUSEEVENTF_VIRTUALDESK`） | Enigo（需 Accessibility） | Enigo | Best-effort；失敗回明確錯誤 |
| 截圖與顯示器（`Display`） | XCap（主螢幕與多螢幕／IDD 虛擬螢幕實體像素） | XCap | XCap | 依桌面 Portal 權限 |
| 找圖（`locate` / `opencv`） | 精確比對 + 純 Rust FFT / 積分圖（`opencv` 相容旗標） | 同左 | 同左 | 同左 |
| 視窗控制（`Window`） | **完整 Win32**（`EnumWindows`、`SetForegroundWindow`、Scoped `PerMonitorV2` DPI Guard） | `UnsupportedPlatform` | `UnsupportedPlatform` | `UnsupportedPlatform` |
| Fail-safe / Pause | 必做 | 必做 | 必做 | 必做 |

### 7.2 座標、公開型別與錯誤

- **座標系**：原點為主螢幕左上 `(0, 0)`，X 向右、Y 向下，單位為實體像素（`i32`）。多螢幕／虛擬桌面座標可為負數。
- **公開型別**：`Point`、`Size`、`Rect`（含相容別名 `pub type Box = Rect`）、`Rgb`、`MouseButton`、`ScrollDirection`、`Screenshot`、`Display`、`Window`、`Settings`、`LocateOptions`、`Tween`、`KeyHold`、`center(Rect) -> Point`。
- **錯誤列舉（`autogui::Error`）**：`FailSafe(Point)`、`ImageNotFound`、`UnsupportedPlatform`、`FeatureDisabled(&'static str)`、`InvalidArgument(&'static str)`、`PermissionDenied(&'static str)`、`WindowNotFound`、`Input(String)`、`Screenshot(String)`、`Io(std::io::Error)`。
- **找圖找不到行為**：預設回傳 `Err(Error::ImageNotFound)`；呼叫 `set_raise_image_not_found(false)` 後改回傳 `Ok(None)` / 空 `Vec`。

### 7.3 `Settings` 與 Fail-Safe / Pause 規則

```rust
pub struct Settings {
    pub pause: Duration,             // 預設 100ms（MCP Session 預設 25ms，內部驗證明細用 PauseGuard::zero）
    pub failsafe: bool,              // 預設 true
    pub failsafe_points: Vec<Point>, // 預設主螢幕四角
    pub minimum_duration: Duration,  // 預設 0；小於此值視為瞬間移動
    pub darwin_catch_up: Duration,   // 預設 10ms；僅 macOS 事件後額外睡
}
```

每次會送出輸入、截圖、改視窗或找圖掃描的公開方法：
1. 若 `failsafe` 開啟，檢查目前滑鼠位置是否命中 `failsafe_points`，命中則回傳 `Err(Error::FailSafe(pos))`（進行中的按鍵/滑鼠按住仍需釋放清理）。
2. 依設定執行 `thread::sleep(pause)`（MCP 內部非變異驗證與輪詢以 `PauseGuard::zero` 暫停 sleep 但**保留 fail-safe 檢查**）。

### 7.4 滑鼠、Tween 與鍵盤 API

- **Tween**：支援 `linear` 及完整 `ease_{in,out,in_out}_{quad,cubic,quart,quint,sine,expo,circ,elastic,back,bounce}`。
- **滑鼠方法**：`size`、`position`、`on_screen`、`move_to`、`move_rel`、`move_to_xy`、`move_to_display`、`drag_to`、`drag_rel`、`click`、`click_xy`、`click_button`、`click_ex`、`double_click`、`triple_click`、`right_click`、`middle_click`、`mouse_down`、`mouse_up`、`scroll`、`hscroll`、`scroll_at`。
- **鍵盤方法**：`write`（含 deprecated `typewrite` 別名）、`press`、`press_times`、`key_down`、`key_up`、`hotkey`、`hold`（回傳 `KeyHold<'_>` 於 `Drop` 時釋放按鍵）。支援 `a–z`、`0–9`、`enter/return`、`tab`、`space`、`backspace`、`delete`、`esc/escape`、方向鍵、`home/end/pageup/pagedown`、修飾鍵、`f1–f24`、`insert`、`printscreen`、`pause`、`sleep` 及媒體鍵，同時匯出 `autogui::normalize(key: &str)` 供 MCP 預檢。

### 7.5 截圖、顯示器與找圖 API

- **截圖**：`screenshot`、`screenshot_region`、`screenshot_display_region`、`screenshot_to_file`、`pixel`、`pixel_matches_color`。
- **顯示器（`Display`）**：`Display::all()`、`validate()`、`bounds()`、`name()`、`friendly_name()`、`is_primary()`。任何拓撲變更均使舊 `Display` 快照驗證失敗（Fail-Closed）。
- **找圖（`LocateOptions`）**：支援 `grayscale`、`confidence`（需 `opencv` feature，底層以純 Rust FFT + 整數積分圖計算標準化互相關並逐一直接驗證）、`region`、`min_search_time`。`locate_all` 預設對 IoU > 0.3 的重疊結果進行非極大值抑制。

### 7.6 Windows 視窗控制 API

- **查詢**：`get_all_windows`、`get_all_titles`、`get_active_window`、`get_windows_with_title`（大小寫敏感）、`get_windows_with_title_ci`（大小寫不敏感）、`get_windows_at`。
- **`Window` 方法**：幾何查詢（`title`、`hwnd`、`left/top/right/bottom/width/height/size/box_rect/topleft/center/area`）、狀態查詢（`is_minimized`、`is_maximized`、`is_active`）、與狀態控制（`activate`、`maximize`、`minimize`、`restore`、`close`、`hide`、`show`、`move_to`、`move_rel`、`resize_to`、`resize_rel`）。
- **身份與幾何保證**：內部驗證 `HWND` 與起源程序/執行緒身份；`resize_to` / `move_to` 若遇最大化視窗先 `restore` 再套用；`activate` 若遇 Windows 前景鎖定必須明確回傳 `PermissionDenied`。
