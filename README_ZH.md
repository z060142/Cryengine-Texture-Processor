# CryEngine Texture Processor

[English](README.md)

把 PBR 貼圖組與 FBX 模型轉成 CryEngine 可直接使用的資產。
自動將 Metalness + Base Color 材質轉換為 CryEngine 的 Glossiness + Reflectance
材質，輸出 `_diff` / `_spec` / `_ddna` / `_displ` TIF，並經 RC.exe 編成 DDS。
FBX 模型則輸出 `.mtl`、`.mtl.cryasset` 與 RC 導入請求。

![工作台](docs/images/workbench.png)

## 程式

| 執行檔 | 用途 |
|---|---|
| `texproc-gui` | 日常用的工作台：審閱分組、批次轉換、通道路由、FBX 導入與模型導出 |
| `texproc` | 貼圖 CLI：`scan` 分組成 JSON，`process` 轉出 TIF |
| `converter` | FBX CLI：`convert` 出 `.mtl` + RC 請求，另有 `dump` / `report` / `validate` / `locate-rc` |
| `ce-schema` | 上面三者共用的 CryEngine 規則表（函式庫，非執行檔） |

## 建置

```powershell
cargo build --release
```

需要 Windows 與 stable Rust。執行檔皆靜態連結，輸出在 `target/release/`。

## 驗收

```powershell
.\run_gates.ps1          # 加 -SkipRC 略過 RC.exe 測試
```

只能在 PowerShell 跑（Git Bash 會改寫 `/` 開頭的參數）。需要 `cargo` 與 `uv`；
找不到 RC.exe 時 RC 測試自動略過。

## 找 rc.exe

依序：設定的 RC Path → `CE_RC_EXE` → 登錄檔 `ENG_RootPath` → `cryengine.json`
→ Launcher 的 `enginesDir` → `S:\` 舊預設。不搜尋 `PATH`（那裡的 `rc.exe`
通常是 Windows SDK 的）。`converter locate-rc` 會列出所有候選。
