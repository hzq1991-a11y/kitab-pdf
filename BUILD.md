# Building kitab-pdf

## What you need

- **Windows 10/11 x64** — the GPU path targets D3D12 through wgpu; other platforms
  are untested.
- **Rust 1.92 or newer** with the MSVC toolchain
  (`rustup default stable-x86_64-pc-windows-msvc`). The workspace uses edition 2024.
- **Visual Studio Build Tools** with the *Desktop development with C++* workload and
  a Windows SDK. MuPDF's C sources are compiled by `mupdf-sys` during the build.
- **LLVM** — `bindgen` needs `libclang`. Set `LIBCLANG_PATH` to the directory that
  contains `libclang.dll` (for example `C:\Program Files\LLVM\bin`).
- **Git**.

## Required directory layout

The workspace references the Kitab fork by relative path, so the two checkouts must
sit next to each other in this shape:

```
<root>/
  kitab-pdf/            this repository
  spike/
    kitab/              the Kitab fork, branch upgrade/kitab-1.10.0
```

`kitab-pdf/Cargo.toml` patches `gpui` to `../spike/kitab/vendor/gpui-0.2.2`, and the
application crate depends on `kitab-core`, `kitab-theme`, `kitab-ui` and `kitab-os`
from `../../../spike/kitab/crates/`. Nothing else in the tree expects `spike/` to
exist.

```powershell
git clone https://github.com/hzq1991-a11y/kitab-pdf
git clone https://github.com/hzq1991-a11y/kitab  spike/kitab
git -C spike/kitab switch upgrade/kitab-1.10.0
```

Kitab generates its patched GPUI checkout rather than committing it (`vendor/` is
ignored upstream). Run that step once before building:

```powershell
cd spike/kitab
python tools/patch_gpui.py       # writes vendor/gpui-0.2.2
cd ../..
```

If you already have both clones elsewhere, a directory junction works as well:

```powershell
cmd /c mklink /J ..\spike\kitab C:\path\to\your\kitab
```

## Build and test

```powershell
cd kitab-pdf
cargo build --release -p kitab-pdf-app        # the shell application
cargo test  --release -p kitab-engine-pdf     # engine, routing, tiles, GPU, compositing
cargo test  --release -p kitab-ui             # the shell this engine plugs into
```

The first build is the slow one: MuPDF is compiled from source, and the release
profile uses fat LTO with a single codegen unit. Later builds are incremental.

Useful binaries:

| Command | Purpose |
|---|---|
| `cargo run --release -p kitab-pdf-app -- file.pdf` | open a document in the Kitab shell |
| `cargo run --release -p kitab-viewer -- file.pdf` | minimal single-window viewer |
| `cargo run --release -p kitab-hep-cli -- render-pdf file.pdf --page 0 --scale 2 --out p.png` | render a page headlessly |

## Troubleshooting

- **`MSB4175: failed to load the task factory XamlTaskFactory`** — MuPDF's build
  invokes .NET Framework 4 tasks that a low-integrity or sandboxed toolkit cannot
  load. Build from a normal, interactive terminal.
- **`libclang.dll not found` / bindgen failure** — set `LIBCLANG_PATH`.
- **No GPU page, everything renders on the CPU** — `KITAB_PDF_TRACE=<file>` records
  `gpu: opening the renderer…` and either a device name or the reason the device was
  not opened. `KITAB_PDF_NO_GPU=1` forces the CPU path deliberately.
- **A page looks wrong** — `KITAB_PDF_TRACE` also records `compile page=… detail=…`
  and any `fell back` decision, which names the feature the native path declined.
