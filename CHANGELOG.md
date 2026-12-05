# Changelog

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
