# Changelog

## v0.1.0-d60 — 2026-12-08

First pages stop flickering once a document is idle.

### A visible page and its prefetch stay resident

- The reader sized its page-cache budget from `width * scale * height * scale *
  4` truncated to `usize`, but the engine returns images whose two axes are
  rounded independently. On a scanned book at a large window the visible page
  (2108×3082) and the prefetched next page (2108×3189) needed a few KiB more
  than that estimate reserved, so inserting the second evicted the first. The
  completion notify then requested the evicted page again, and the same two
  pages were re-rendered about every 7 ms until a scroll changed the row
  window — the "first page keeps flickering, stops after scrolling" report.
- The budget now ceils each axis before multiplying (`page_image_bytes` in
  `crates/kitab-ui/src/reader.rs`), which matches what the renderers allocate.
  Row windowing, LRU order and the 32 MiB floor are unchanged; pixel quality,
  decode resolution and the area cache are untouched.
- Measured on the two reported books across four window sizes, 12 independent
  cold opens: no whole-page request in a 2.4 s idle window, pixel-identical
  idle screenshots, zero image misses; scroll-and-return screenshots still
  differ by 504k–1.30M pixels. The full product regression passes 301 tests.
- Cost: none measurable. The budget only grew by the rounding difference of the
  pages in the row window.

### Also in this snapshot

- D55–D58: print settings, paper/layout preview, n-up, booklet and poster
  imposition, crop marks and labels, vector PDF export, and the Explorer print
  entry with its task lifetime.
- D59: the area-filtered scene is reused per page and exact scale inside the
  per-document scene cache, with cancellation checks inside the filtering loop.

## v0.1.0-d54 — 2026-12-07

Fine MRC mask detail survives scene compilation, and the fused image is
measured against independent MuPDF.

### Scanned covers keep their text strokes

- A page whose colour plane is a small JPEG 2000 image and whose `/SMask` is a
  much finer 1-bit JBIG2 mask — 3468×4937 against 289×412 on the reported
  cover — used to be fused on the colour grid. The mask was sampled at up to
  2×2 points per output pixel, turning 17,121,516 mask samples into 119,068.
  Thin strokes were gone before any renderer saw them; a higher decode
  resolution or the area prefilter could not bring them back.
- Fusion now takes the larger grid on each axis, resamples the colour plane
  onto it, and copies mask samples point for point when the grids coincide.
  The image matrix is compensated by the size ratio, so the page rectangle,
  rotation and shear are unchanged, and rows still come from the existing
  bitmap pool.
- Against independent MuPDF on that cover the page-mean error falls from 1.783
  to 0.705 (0–255 levels), and the publisher imprint crop from 20.384 to
  5.688. GPU whole-page and tile payloads agree within 1 level; the CPU and GPU
  agree within 0.302 mean.
- The fused RGBA must fit 256 MiB and each side must fit `u16`; the allocation
  is refused before it happens. A missing callback or a failed fusion marks the
  page failed, so the router refuses the cache and renders that request with
  MuPDF rather than caching a degraded page.
- Cost: one such page carries about 70 MB instead of 0.4 MB, so fewer pages fit
  the byte-budgeted scene cache; pages over the budget fall back whole-page.
- Tests: `mrc_image_masks.rs` covers gray and RGB fine masks on one or both
  axes, inverted masks, an all-opaque mask that stays byte-identical to the
  no-mask control, Area and bilinear tiles, the oversized-page rejection, and
  the GPU payload. Product suite 292 passed; examples check and release build
  both status 0.

## v0.1.0-d51 — 2026-12-07

Two display settings surfaced through `kitab-ui`, an area prefilter for reduced
images, and a guard for ambiguous embedded cmaps.

### Tab width and PDF image settings

- Settings › Appearance › Tabs gains **Maximum tab width**: 80, 120, 160, 220
  (default), 280 or 360 logical pixels. At 80 px a tab drops its file icon and
  marks the open document by colouring its name instead.
- Settings › Reading › PDF image rendering gains **Decode resolution**
  (automatic / high / original) and **Image scaling** (nearest neighbour /
  smooth / antialiased). Smooth and nearest are the existing bilinear and
  sampling paths; *original* decodes the source pixels instead of the preview
  resolution the JPEG path normally picks, and *antialiased* averages the source
  pixels each page pixel covers before sampling.
- The antialiased path is a scene rewrite, not a different sampler, so it
  applies to the CPU and GPU renderers alike, tiles included. It accepts images
  stored rotated by 90° — the common case for scanned books — and falls back to
  bilinear for sheared or non-uniformly scaled images, and when enlarging.
- Measured on a real 4412×6126 scan reduced to 386×278, against an ideal
  equal-area reduction: mean difference 7.10 (smooth) versus 0.69 (antialiased);
  gradient energy 35.9 versus 25.9 against 26.9 for the ideal. Cost per page:
  12.4 → 14.7 ms with automatic decoding, 40.8 → 47.6 ms at original resolution.
- Changing either setting bumps a revision on
  `PdfSceneEngine::set_image_render_settings`, which invalidates compiled
  scenes, tiles and completed GPU pages and cancels superseded requests. Pages
  routed to the MuPDF fallback keep that engine's defaults.

### Ambiguous embedded format 4 cmaps (D50)

- Embedded TrueType fonts whose format 4 cmap has duplicate or out-of-order
  overlapping segments previously produced valid-looking but wrong glyph ids.
  The cmap reader now detects the records that actually take part in a lookup —
  including read-fonts' DMAP fast path — and the page reports
  `ambiguous embedded font cmap` and routes to MuPDF instead of caching wrong
  glyphs. CID fonts and CFF faces do not use that cmap and are unaffected.

### Gates

- `kitab-engine-pdf` product suite 281 passed (254 at d48), `kitab-ui` /
  `kitab-core` 217 (208), plus the examples check and the release build.
- New regression `crates/kitab-engine-pdf/tests/image_settings.rs` opens the
  shared D3D12 texture on an independent device and checks pixels, cache hits
  and tiles for every setting combination; `crates/kitab-engine-pdf/tests/font_format4_oracle.rs`
  builds eleven self-contained PDFs for the cmap cases.

### Release binaries

- `kitab-pdf-app.exe`: 51,062,240 bytes, SHA-256
  `EC91033201E8B8D39F45D7202DAD48F8DB48694C8457900950271B73A244E5C7`
- `kitab_shell.dll`: 336,864 bytes, SHA-256
  `8E6DED1FF8C8C216D623054C016688EDB2DA1413CD5C1BB90D6E0E7C0877F727`
- `kitab-pdf-app.zip`: 21,830,576 bytes, SHA-256
  `FA767C607B1215E45190D197FDB527A6C478C66A9C6FF29E18A8C795E28A9D68`

## v0.1.0-d48 — 2026-12-05

First public snapshot of the native PDF engine and the Kitab fork it plugs into.

### What this is

`kitab-pdf` renders PDF pages with an in-process Rust pipeline instead of sending
every page through MuPDF: hayro's interpreter produces a `PageScene`, and that scene
is rasterised by `vello_cpu` on the CPU or by `vello` on wgpu/D3D12 on the GPU. The
same scene serves tiles and whole pages, so the two paths cannot drift in geometry.
Pages that use something the native path declines are routed to MuPDF one page at a
time, which keeps a document readable while the gap is measured.

### Covered by the native path

- fills and strokes, glyph outlines, images (including 1-bit `ImageMask`), shading
  and gradients, Type 3 glyphs, clipping;
- soft masks, alpha and grayscale-luminosity, and transparency groups;
- the sixteen PDF blend modes, including nested groups and non-isolated groups;
- tiles that are pixel-identical to the same region of the whole page;
- multi-threaded CPU rasterisation with runtime AVX2/SSE2 pixel paths, and GPU pages
  handed to the shell as shared D3D12 textures with a completed-page cache.

### Known limits

These cases deliberately fall back to MuPDF rather than approximate:

- colour (luminosity) masks that are not grayscale;
- Type 3 glyphs with their own non-normal blend mode beyond a single opaque solid
  primitive, and overlapping `d0` Type 3 glyphs under a soft mask;
- text painted with both fill and stroke when `/ca` or `/CA` is not 1 (PDF knockout
  semantics the scene does not model);
- some non-RGB group or page colour spaces;
- on the GPU, a non-normal blend mode that starts while a clip is still open — those
  pages render on the CPU.

Other limits: only Windows is exercised; a document fallback scans the system font
collection once (about 1.4 s here); pages with hundreds of thousands of drawings are
split into chunks before encoding.

### Verification

| Suite | Tests |
|---|---|
| `kitab-engine-pdf` product tests | 254 |
| `kitab-ui` / `kitab-core` | 208 |
| `kitab-hep` | 7 |
| targeted MuPDF rendering oracles | 32 |

Release binaries are Windows x64, built with the fat-LTO release profile.

### Assets

`kitab-pdf-app.zip` — `kitab-pdf-app.exe` plus `kitab_shell.dll`:

- ZIP: 21,807,655 bytes, SHA-256 `01BC0A4CDA2ED3D9BDA896D3BE45572E8FE67B121F5A7F7B1189B2EB0063C95E`
- EXE: 50,985,440 bytes, SHA-256 `D802F0D7A5045A263456543FFD827B8EB652DA4AD981FE7934962E75FE43A3E9`
- DLL: 336,864 bytes, SHA-256 `8E6DED1FF8C8C216D623054C016688EDB2DA1413CD5C1BB90D6E0E7C0877F727`

The binaries are signed with a local self-signed certificate (`CN=Kitab PDF (Local)`).
Windows will report an unknown publisher; the signature only proves the files were not
altered after signing.

Building from source is documented in [BUILD.md](BUILD.md) and needs a sibling checkout
of the [Kitab fork](https://github.com/hzq1991-a11y/kitab) on branch
`upgrade/kitab-1.10.0`.

### License

AGPL-3.0-or-later. See [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md).
