# kitab-pdf

A native PDF rendering core for [Kitab](https://github.com/t21dev/kitab).

`kitab-pdf` replaces MuPDF on the page-rendering hot path with an in-process Rust
pipeline: **PDF → `PageScene` (hayro) → CPU (`vello_cpu`) or GPU (`vello` on wgpu)**,
delivered to `kitab-ui` through its existing `DocEngine` trait. Pages that need
something the native path does not implement are routed to MuPDF per page, so a
document still renders while coverage is built up.

![kitab-pdf Home](docs/images/QQ_2026-12-05_21-26-53.png)
![kitab-pdf rendering a form PDF](docs/images/QQ_2026-12-05_21-26-23.png)

<p align="center"><em>A form page rendered by the native path inside the Kitab shell.</em></p>

## Why

MuPDF renders a page as one opaque operation. Reading it back, patching it, or
reusing its output across a tiled, zoomable, GPU-accelerated UI is awkward. The
native path keeps the page as an explicit scene graph instead:

- `PageScene` is a plain data structure — inspectable, cacheable, testable.
- The same scene feeds the CPU rasteriser (tiles, print, headless) and the GPU
  renderer (interactive pages), so the two cannot drift apart in layout.
- Tiles are rendered from the same scene, at the same geometry, as the full page.

## Status

Validated by the repository's own test suites (release profile):

| Suite | Tests | What it covers |
|---|---|---|
| `kitab-engine-pdf` (product) | 281 | engine trait, routing, tiles, GPU path, caches, compositing, image settings |
| `kitab-ui` / `kitab-core` | 217 | the shell the engine plugs into |
| `kitab-hep` | 7 | legacy HEP container path |
| targeted rendering oracles | 32 | per-feature comparison against MuPDF |

Rendering features exercised against MuPDF output through hand-built PDFs and
real documents: fills and strokes, glyph outlines, images (including 1-bit),
shading/gradients, soft masks (alpha and luminosity), transparency groups,
non-normal blend modes, Type 3 glyphs, clipping, and tile/full-page equality.
CPU rendering is multi-threaded and SIMD-accelerated; the GPU path renders on
D3D12 through wgpu and hands the shell a shared texture.

## Known limits

The native path deliberately declines what it cannot do exactly and lets MuPDF
render those pages instead. As of the current release:

- pages whose colour (luminosity) masks are not grayscale;
- Type 3 glyphs that carry their own non-normal blend mode beyond a single
  opaque solid primitive;
- overlapping `d0` Type 3 glyphs drawn under a soft mask;
- text painted with both fill and stroke when `/ca` or `/CA` is not 1;
- some non-RGB group or page colour spaces;
- on the GPU, a non-normal blend mode that begins while a clip is still open
  (rendered on the CPU instead);
- platforms other than Windows are not exercised by CI or by release builds.

The engine reports every fallback through `KITAB_PDF_TRACE`, so the coverage
gap is measurable rather than assumed.

## Build

Windows, Rust 1.92+, and a sibling checkout of the Kitab fork — see
[BUILD.md](BUILD.md) for the exact layout, prerequisites and commands.

```powershell
cargo build --release -p kitab-pdf-app
cargo test  --release -p kitab-engine-pdf
```

## Layout

```
crates/kitab-pdf-scene   PDF → PageScene, via hayro's Device
crates/kitab-render-cpu  PageScene → bitmap (vello_cpu), tiles and full pages
crates/kitab-render-gpu  PageScene → GPU texture (vello on wgpu/D3D12)
crates/kitab-engine-pdf  DocEngine implementation, routing, caches, fallbacks
crates/kitab-engine-mupdf  MuPDF engine used for fallback pages
crates/kitab-pdf-app     the Kitab shell application
crates/kitab-viewer      minimal single-window viewer (scene and HEP sources)
crates/kitab-hep         legacy HEP archive reader and CPU renderer
crates/kitab-hep-cli     `hep` command line: info / scene / render / render-pdf
vendor/                  pinned upstream crates with the patches this engine needs
docs/                    development log and format notes
```

The vendored crates in `vendor/` are patched copies of `hayro`, `vello`,
`vello_encoding` and `gpu-allocator`; `Cargo.toml` points `[patch.crates-io]` at
them. `docs/DEVLOG.md` records, in rough chronological order, what each stage
fixed and the measurements behind it.

## Runtime switches

Useful when investigating a document or a performance question; all are optional.

| Variable | Effect |
|---|---|
| `KITAB_PDF_TRACE=<file>` | append one line per compile/render/fallback decision |
| `KITAB_PDF_LOG=<file>` | append application milestones (startup, GPU open) |
| `KITAB_PDF_NO_GPU=1` | keep everything on the CPU |
| `KITAB_PDF_NO_GPU_CACHE=1` | disable the completed-page GPU cache |
| `KITAB_PDF_CPU_THREADS=1` | serial CPU reference path |
| `KITAB_PDF_BITMAP_THREADS=1` | single-threaded bitmap packing |
| `KITAB_PDF_TEXT_GAMMA`, `KITAB_PDF_TEXT_GAIN` | adjust text darkening and stroke gain |
| `KITAB_PDF_TEXTURE_BUDGET_MB=<n>` | GPU texture cache budget |
| `KITAB_PDF_GPU_IDLE_S`, `KITAB_PDF_GPU_DROP_S` | idle and drop timers for GPU pages |

## License

AGPL-3.0-or-later, like Kitab itself. See [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md)
for the upstream projects this work builds on.
