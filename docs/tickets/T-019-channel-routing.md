# T-019 — 輸出通道路由（patch）：converter 路由層 + GUI 節點視窗

狀態：DONE（2026-12-08 隨 v2.4.0 發布；業主實際操作 GUI 驗收通過；回歸改以上一版為基準，v2.3.0 對照輸出逐 byte 相同）
業主裁決（2026-12-07，經小黑板）：
- 使用者可以自行指定每個輸出插槽的來源，例如 alpha 改吃 ARM 某通道、specular 兼做 SSS。
- GUI 用**節點視窗**：在 group 上連點兩下開啟；**只接線，不做任何運算節點**。
- 打開節點視窗時，**預設 patch 已經接好**，是真的線，可以直接拖走、重接、刪除。
- 左欄要列出**中間層**（虛線框，排在原始檔下面）。
- 節點**固定左右兩欄**，不能自由拖動。
- 要做**預設集**，可以一次套用到多個 group。

## 一、converter 層（texproc）

### 1. 來源參照
- 語法：`src.<slot>[.<ch>]`、`int.<slot>[.<ch>]`。`<ch>` 可以是 `r|g|b|a`，省略代表整張圖。
- `src.*` 對應 `SourceTextures` 的欄位；`int.*` 對應 `IntermediateTextures` 的欄位。
- **不開放 `out.*`**，這樣 output 之間沒有相依，不用排順序。
- 載入設定時就驗證：slot 名稱錯、通道超出範圍都直接報錯。

### 2. 目標插槽與預設 patch
| 插槽 | 預設（照順序找，第一個存在的就用） |
|---|---|
| `diff.rgb` | `int.albedo`, `src.diffuse` |
| `diff.a` | `src.alpha` |
| `spec.rgb` | `int.reflection`, `src.specular` |
| `ddna.rgb` | `int.normal`, `src.normal` |
| `ddna.a` | `int.glossiness` |
| `displ` | `int.height`, `src.displacement`, `src.height` |
| `emissive.rgb` | `src.emissive` |
| `sss.rgb` | `src.sss` |

- 預設表就是現在 `output.rs` 各 `export_*` 裡寫死的 `.or_else` 鏈，**只是改寫成資料**。
- 使用者覆寫的插槽只接一個來源，不是候選清單。另外可以設成 `none`（不輸出這個插槽）。
- 覆寫的插槽找不到來源時，**不退回預設**：發一條 diagnostic，然後當作沒有來源。這樣使用者接錯線會被看到。
- `generate_missing_*` 的 fallback 仍然排在路由解析之後。

### 3. 通道數轉換（只做拷貝，不做運算）
- 單通道接到 RGB 目標：複製到三個通道。
- RGB 接到單通道目標（`*.a`、`displ`）：先 `gray()`。
- **不碰轉換函數（transfer function）**。全 repo 的 transfer function 呼叫點仍然只有 INT-REFLECTION 和 OUT-DIFF AO 兩處。
- ~~資料圖通道接到色彩插槽時發 diagnostic 警告~~（實作時修正：batch 的警告會進 `ProcessedGroup.failures`，刻意的 patch 每組都報一次會像錯誤。改由 GUI 節點視窗在接線時提示，converter 只對「找不到來源」發警告）。

### 4. 後處理維持跟著目標走
`sss_intensity`、`emissive_brightness`、displ 複製成 RGBA、`normal_flip_green`、AO multiply 都不動。`_ddna`/`_ddn` 改成看「`ddna.a` 有沒有解析到來源」。縮放規則照 T-017：主圖用 `resize_for_output`，副圖用 `resize_to` 對齊主圖。

### 5. 設定與資料結構
- `TextureSettings` 加 `routing: Routing`（全域覆寫）。因為多了這個欄位，`TextureSettings` 會失去 `Copy`，呼叫點要跟著改成 `Clone` 或傳參考。
- 每個 group 自己的覆寫：`process_scan_group` 和 `process_scan_parallel` 要能接收逐 group 的 `Routing`，例如 `HashMap<group key, Routing>`。合併規則：預設 ← 全域 ← group。
- `settings.rs`：`"routing": { "diff.a": "src.arm.b", "sss.rgb": "int.reflection" }`，可以讀寫來回。
- `batch.rs` 的 `source_is_required`：路由引用到的來源一定要載入，不然像 `arm` 會被當成不需要而跳過。
- 預設集存成獨立的 JSON 檔，格式跟 `routing` 物件一樣。

### 6. CLI
~~`--route <slot>=<ref>`~~（實作時修正：CLI 契約凍結，不加旗標）。CLI 改由兩個既有檔案帶入：settings JSON 的 `"routing"`（全域層），以及 groups JSON 每個 group 的 `"routing"`（group 層）。兩者都只有在非空時才寫出，所以沒有 patch 的檔案格式不變。

## 二、GUI（texproc-gui）

### 開啟
在群組表的 group 名稱上連點兩下，開啟一個 `egui::Window`，標題是 group 名稱。

### 版面（兩欄固定，不能拖動節點）
- **左欄：來源。**
  - 上半部是原始檔，每個檔一個節點，每個實際存在的通道一個接口，另外加一個整張圖的接口。
  - 下半部是中間層節點（虛線框），只列這個 group 跑完 Stage 1 之後真的會有的項目。
  - 中間層要知道哪些存在，就得先跑 Stage 1，或從來源推算。建議做法：從有哪些來源推算可能存在的中間層，不要為了開視窗去跑影像運算。
- **右欄：目標。** 節點 `_diff`（RGB、A）、`_spec`、`_ddna`（RGB、A）、`_displ`、`_em`、`_sss`。
- 接線用 painter 畫三次貝茲曲線，**不加新依賴**。

### 互動
- 打開時預設 patch 已經接好（一般線色）；使用者改過的線用黃色。
- 從來源接口拖到目標接口就是接線。每個目標接口只收一條線，接新的會取代舊的；一個來源接口可以接多個目標。
- 右鍵目標接口：「還原預設」、「不輸出」。
- 預設來源在這個 group 裡不存在時，目標接口留空，旁邊用灰字寫「預設：sss（本組沒有）」。
- 底部按鈕：**還原全部**／**存成預設集**／**套用預設集**（下拉選單）／**套用到其他選取的 group**／**確定**。

### 群組表
新增一欄「patch」：沒有改過顯示 `—`，改過顯示被覆寫的插槽數。滑鼠移上去列出每一條改過的線。

### 狀態保存
- group 的覆寫跟著 GUI 的工作階段走，因為 T-B03 規定分組是暫態。
- 預設集存檔，路徑記在偏好設定裡。
- 文字照 T-018 的規則放進 `i18n.rs`；`diffuse`、`alpha` 這類術語不翻。

## 驗收（DoD）
- **錨點：** 沒有任何覆寫時，T-011 錨點 1–7 和 T-017 錨點全綠，輸出跟現在逐 byte 相同。
- **新測試：**
  1. `diff.a = src.arm.b` → `_diff` 的 alpha 等於 ARM 的 B 通道。
  2. `sss.rgb = int.reflection` → `_sss` 等於 `_spec` 乘上 `sss_intensity`。
  3. 覆寫找不到來源時有 diagnostic，而且不會退回預設。
  4. `ddna.a = none` → 輸出 `_ddn`。
  5. 設定 JSON 可以讀寫來回。
  6. 只被路由引用的來源有被載入。
- **GUI 手動劇本：** 連點兩下開啟 → 看到預設 patch → 把 `arm.B` 接到 `_diff A`、把 `reflection` 接到 `_sss` → 確定 → 群組表顯示 2 → 處理 → 用預覽確認輸出。
- `run_gates.ps1 -SkipRC` 全綠；clippy、fmt 通過。

## 明確不做
- 運算節點（invert、multiply、levels 等）。
- `out.*` 參照。
- 自由拖動的節點佈局。
- 輸入端重新指定通道（Stage 1 之前的 remap，例如自訂 ARM 排列）。這件事另外開票。

## 執行結果：converter 層（2026-12-07）

- 新模組 `texproc/src/routing.rs`：`TargetSlot` / `SourceSlot` / `IntermediateSlot` / `Channel` / `ChannelRef` / `Route` / `Routing`、預設鏈、`resolve()`。
- `output.rs`：六個 exporter 改走 `resolve()`；`Stage2Report.warnings`；`TextureSettings.routing`（失去 `Copy`）與 `for_group_routing()`。
- `grouping.rs`：`ScanGroup.routing`（serde default，空時不寫出）。
- `batch.rs`：每組用合併後的 routing；`source_is_required` 會把 routing 引用到的來源（含中間層的依賴）一併載入，記憶體估算也一樣。
- `settings.rs`：讀寫 `"routing"`，空時不寫出。
- `none` 的語意：主插槽（diff/spec/ddna/displ/emissive/sss）= 不輸出、不走 fallback；alpha 插槽 = 沒有 alpha（`ddna.a = none` 輸出 `_ddn`）。

### 驗證
- `cargo test -p texproc --lib`：98/98（含新測試 14 個：routing 5、output 6、settings 1、batch 2）。
- 沒有 patch 時與預設逐 byte 相同：`t019_empty_routing_is_identical_to_default_settings`，加上原有的 T-011/T-017 錨點單元測試全綠。
- **版本前後對照（2026-12-08）**：重構已完成，業主決定不再以 Python 為基準，錨點 7 不再列為缺口。改為比對上一版：`v2.3.0` 與本分支的 `texproc process` 跑同一批合成輸入（5 組、19 張：metal/rough 全套、spec/gloss＋SSS、ARM、只有 basecolor、只有 height；含非正方形、奇數尺寸、16-bit、RGBA），分別用預設設定與一組非預設設定（128、diffuse_ao、process_metallic、metal_gate、generate_missing_*、dither、ORM 等），輸出 18／26 個檔案 **SHA-256 全部相同**。
- `converter` 的 `cli_contract` 有 2 個失敗（`output_io_failure_exits_one`、`missing_preserve_mtl_reference_exits_two`）：`fixtures/car/car.fbx` 等檔案不在本機，跟本票無關。
- clippy `-D warnings` 與 `cargo fmt --check` 在本票之前就不乾淨（`grouping.rs`、`io.rs`、`converter` 等）。本票新增或修改的程式碼沒有新的 clippy 問題，`routing.rs` 已 rustfmt。

## 執行結果：GUI 節點視窗（2026-12-07）

- `texproc-gui/src/patch.rs`（library，無 egui，可測）：左欄節點與接口、從檔案推算可用的中間層（開視窗不解碼影像）、每個目標接口的接線狀態（預設／自己接的／全域的／來源不存在／不輸出）、資料圖接到顏色插槽的判斷。
- `texproc-gui/src/patch_window.rs`：兩欄固定的節點視窗，用 painter 畫貝茲曲線，沒加新依賴。
  - 打開時預設 patch 已接好；這組自己改的線是黃色，來自全域設定的是藍色，來源不存在的接口是紅色並寫出原因。
  - 拖曳接線；右鍵輸出接口：還原預設／不輸出。
  - 底部：全部還原、套用預設集、存成預設集、刪除預設集、套用到所有組、確定、取消。改動只在按「確定」時寫回。
- 群組表：連點兩下 group 名稱開視窗；新增「Patch」欄，顯示覆寫數，滑鼠移上去列出每條線。
- 重新掃描（加檔案等）時，patch 依 group key 保留。
- 預設集存在 GUI 偏好設定（`gui-state.json` 的 `routing_presets`）。

### 跟票不同
- **「套用到其他選取的 group」改成「套用到所有組」**：群組表只能單選，沒有多選可以依據。
- **預設集不另存檔案**：存在偏好設定裡，不需要選路徑。

### 驗證
- `cargo test -p texproc-gui`：lib 17/17（新增 patch 4、ReviewDocument 1）、bin 45/45（8 ignored 為原有）。
- 新檔案沒有 clippy 問題，已 rustfmt。
- **還沒有實際操作過視窗**：本機的螢幕擷取抓到別的視窗，為了不操作使用者的桌面就停止了。需要業主照 DoD 的手動劇本跑一次。

## 追加（2026-12-07，業主要求）

- **預覽窗格**：patch 視窗右邊切一個窗格。點選任一節點（原始檔、中間層、輸出）就預覽它。上面是大圖，下面是 RGB、RGBA、R、G、B、A 六張小圖，點小圖會換大圖顯示的內容。RGBA 畫在棋盤格上；沒有的通道顯示「—」。
  - 開視窗時在背景把這組來源解碼並縮到最長邊 256（`texproc::load_preview_sources`，只縮不放）。
  - 接線或設定一改，就在記憶體重跑 Stage 1 + 2（256 px，不寫檔），所以輸出節點的預覽就是目前 patch 的結果。
- **節點圖縮放**：50%–200%，Ctrl + 滾輪，或底部的 − / 百分比（點一下還原 100%）/ +。
- **連點兩下的範圍**：整個 group 列都有效，不只名稱。會判斷圖層，所以在 patch 視窗裡連點不會打開底下的另一組。

驗證：texproc 99/99（新增預覽載入測試 1 個）、texproc-gui lib 19/19（新增預覽運算 1 個、通道拆分 1 個）。視窗本身同樣還沒有實際操作過。
