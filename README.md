# CryEngine Texture Processor

[中文版說明](README_ZH.md)

Turns PBR texture sets and FBX models into CryEngine-ready assets.
Metalness + Base Color textures are automatically converted to CryEngine's
Glossiness + Reflectance workflow, written as `_diff` / `_spec` / `_ddna` /
`_displ` TIFs and compiled to DDS through RC.exe. FBX models come out as
`.mtl`, `.mtl.cryasset` and an RC import request.

![Workbench](docs/images/workbench.png)

## Programs

| Executable | What it does |
|---|---|
| `texproc-gui` | The everyday workbench: group review, batch conversion, channel routing, FBX import and model export |
| `texproc` | Texture CLI: `scan` groups into JSON, `process` writes the TIFs |
| `converter` | FBX CLI: `convert` writes `.mtl` + RC request; also `dump` / `report` / `validate` / `locate-rc` |
| `ce-schema` | CryEngine rule tables shared by the three above (library) |

## Build

```powershell
cargo build --release
```

Needs Windows and stable Rust. Executables are statically linked and land in
`target/release/`.

## Acceptance gates

```powershell
.\run_gates.ps1          # add -SkipRC to skip the RC.exe tests
```

PowerShell only (Git Bash rewrites `/`-prefixed arguments). Needs `cargo` and
`uv`; RC tests skip themselves when RC.exe is not found.

## Finding rc.exe

In order: configured RC Path → `CE_RC_EXE` → registry `ENG_RootPath` →
`cryengine.json` → the Launcher's `enginesDir` → the old `S:\` default.
`PATH` is never searched (its `rc.exe` is usually the Windows SDK one).
`converter locate-rc` lists every candidate.
