# Notices

`kitab-pdf` is built on, and redistributes parts of, the projects below.

## Upstream application

- **Kitab** — Copyright (C) 2026 t21 dev and contributors.
  <https://github.com/t21dev/kitab> — AGPL-3.0-or-later.
  The Kitab shell, its UI crates and its vendored GPUI patch come from this project.
  The `upgrade/kitab-1.10.0` branch of the sibling `kitab` checkout carries the local
  changes the engine relies on.

## Rendering and PDF

- **MuPDF** — Copyright (C) Artifex Software, Inc. — AGPL-3.0.
  <https://mupdf.com/> — used for pages the native path declines and for the legacy
  engine implementation.
- **hayro**, `hayro-interpret`, `hayro-font`, `hayro-cmap` — Apache-2.0 OR MIT.
  <https://github.com/laurenz-k/hayro> — the PDF interpreter that produces `PageScene`.
  The copies under `vendor/` carry patches described in `Cargo.toml`.
- **vello**, `vello_encoding` — Apache-2.0 OR MIT. <https://github.com/linebender/vello>
  — the GPU renderer backing `kitab-render-gpu`, patched under `vendor/`.
- **vello_cpu** — Apache-2.0 OR MIT. <https://github.com/linebender/vello>
  — the CPU rasteriser backing `kitab-render-cpu`.
- **wgpu** — MIT OR Apache-2.0. <https://github.com/gfx-rs/wgpu>
  — D3D12 backend for the GPU path.
- **gpu-allocator** — MIT OR Apache-2.0. <https://github.com/Traverse-Research/gpu-allocator>
  — vendored with its `windows` version pinned.
- **kurbo**, **peniko** — Apache-2.0 OR MIT. <https://github.com/linebender/kurbo>

## Shell and platform

- **GPUI** — Apache-2.0. <https://github.com/zed-industries/zed>
  — through Kitab's vendored patch, which adds the pieces `kitab-ui` expects.

## Development fixtures

Screenshots under `docs/images/` show Kitab's own synthetic test fixtures, rendered by
this engine. No third-party document content is redistributed.
