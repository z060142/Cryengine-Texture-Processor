# RC 批次排程（內建，取代 RC Broker）

DDS 轉換改由 `texproc-gui` 內建的排程器（`texproc-gui/src/rc_batch.rs`）處理，不再需要 `rc_broker.exe`、`RcBrokerClient.dll` 或任何外部 CLI。排程邏輯移植自 [rc-broker v1.0.0](https://github.com/z060142/rc-broker)：

- 少數幾個長時間執行的 `rc.exe` 子行程，一次轉換一整批檔案，plugin 只載入一次。
- 相容的請求（副檔名、輸出資料夾、RC 選項都相同）才會同批，每批最多 256 個檔案或 512 MiB 估計輸入。
- 資源政策和 broker 相同：預設 worker 數 `min(4, max(2, 邏輯核心/5))`；子行程記憶體總預算約為實體記憶體的 1/3，限制在 4–32 GiB；每次啟動依「目前忙碌的 worker 數」分配執行緒和記憶體（adaptive spawn budget）。
- 每個子行程放進自己的 Job Object：設有 kill-on-close 和單一行程記憶體上限。取消或本程式結束時，不會留下孤兒 `rc.exe`。

## 兩種批次模式

| 模式 | 適用的 rc.exe | 命令 | 逐項結果的來源 |
|---|---|---|---|
| manifest | 打過 rc-broker 補丁 | `rc.exe /rcbatchmanifest=<json> /resultfile=<jsonl> /userdialog=0` | 結果 journal（`cry-rc-result/1`），邊轉換邊回報 |
| file list | 原版 5.7.1（需 `TEXPROC_RC_BATCH=list`） | `rc.exe * /sourceroot=<dir> /listfile=<txt> /threads=N /refresh /userdialog=0` | 輸出檔：啟動前先把舊輸出移到暫存資料夾；新輸出出現、連續兩次輪詢大小不變、且 RC 已關閉檔案，就算完成；子行程結束時再全部檢查一次，沒完成的項目還原舊輸出 |

模式由 `rc.exe` 二進位內是否含有 `rcbatchmanifest` 字串自動判斷，每個路徑只檢查一次：有就用 manifest；**原版 RC 預設不批次，走逐檔 pool。**

### 為什麼原版 RC 預設不用 file list

實機測量（原版 5.7.1 RC，16 邏輯核心、24 GB，48 張 2048² Albedo TIFF）：

| 方式 | 時間 |
|---|---|
| 逐檔 pool，同時 2 / 3 / 5 / 8 / 12 個 rc.exe | 67.0 / 53.4 / **45.6** / 57.4 / 89.1 秒 |
| 單一 file list，`/threads=5` / `16` | 170.9 / 166.6 秒 |
| 3 / 4 / 6 個 file list 並行（每個 1–2 執行緒） | 169.0 / 156.9 / 161.5 秒 |

RC log 顯示原因：同一個 rc.exe 行程裡，第一張貼圖約 2 秒，之後每一張都約 11 秒，與 `/threads` 無關。也就是說原版 RC 長時間執行會越轉越慢，省下的 plugin 載入時間（不到 1 秒）遠不及這個損失。rc-broker 的補丁也沒有修改這部分，所以 manifest 模式是否有同樣的現象，要用打過補丁的 RC 實測才知道。

另外確認：RC 會把輸出 DDS 的修改時間設成來源檔的時間，所以不能用時間戳判斷「這次產生的輸出」，改用「先移走舊輸出」的作法。

file list 模式的參數已對照 5.7.1 RC 原始碼（`ResourceCompiler.cpp`、`ListFile.cpp`）確認：

- **filespec 不可省略：** 位置參數 filespec 是必要的，少了它 RC 只會印出用法；它同時是清單的過濾條件，所以傳 `*`。
- **清單行格式：** 每一行是相對於 `/sourceroot` 的檔名。清單用 `fopen("rt")` 讀取，也就是 ANSI 字碼頁，所以只有 ASCII 路徑會放進清單。
- **輸出位置：** 沒有 `/targetroot` 時，輸出寫在輸入旁邊，和逐檔呼叫相同。
- **工作目錄：** RC 會把自己的 log 寫到工作目錄，所以每個子行程都在自己的暫存資料夾裡執行。

## 退回逐檔

批次無法給出結果的檔案，會改走原本的逐檔路徑（每個檔案一個 `rc.exe`，adaptive pool），所以批次只會省時間，不會漏掉轉換：

- 子行程當掉、超過記憶體上限被 Job Object 終止，或 RC 拒絕批次參數。
- file list 模式下沒有產生新輸出的檔案。逐檔重跑時會回報 RC 真正的錯誤碼。
- 非 ASCII 路徑（file list 模式）。

manifest 模式中，RC 明確回報 `failed`、`missing-output`、`out-of-memory` 的檔案視為最終失敗，不會重跑。

CGF（模型）匯出本來就是單次呼叫，直接執行 `rc.exe`，不經批次。

## 調校

| 環境變數 | 預設 | 作用 |
|---|---|---|
| `TEXPROC_RC_BATCH` | 自動（補丁 RC 用 manifest，原版 RC 逐檔） | `0`：關閉批次，全部逐檔；`list`：強制使用 file list 模式 |
| `TEXPROC_RC_WORKERS` | `min(4, max(2, 核心/5))` | 同時執行的 `rc.exe` 子行程數（1–16） |
| `TEXPROC_RC_MEMORY_MB` | 約 1/3 實體記憶體，限制在 4–32 GiB | 子行程記憶體總預算（64–65536） |
| `TEXPROC_RC_ADAPTIVE` | 開 | `0`：固定的每 worker 平分預算 |
| `TEXPROC_RC_KEEP_TEMP` | 關 | `1`：保留每批的 manifest／清單、journal 和 RC log，方便除錯 |
| `TEXPROC_RC_MAX` | 8 | 逐檔路徑的並行上限（沿用原有設定） |

完成後，GUI 狀態列的 DDS 摘要會顯示這次用了哪種批次模式，以及 worker 數的變化。
