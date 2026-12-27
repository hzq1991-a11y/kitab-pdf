# Local hayro patches

The product workspace pins `hayro-cmap 0.1.1`, `hayro-font 0.5.0`, and
`hayro-interpret 0.9.0` through its Cargo patches. Keep these changes when
upgrading the upstream crates. The bridge and downstream regression fixtures are
part of the contract; replacing the vendor directories alone can restore missing
text or incorrect compositing while still compiling.

The separately patched `hayro-syntax-0.9.0` (CCITT padding, D81/D82 JBIG2 output
and globals reuse) and `hayro-jbig2-0.4.0` (D81 packed-row callback plus opt-in
replay/timing hooks) each have their own `PATCHES.md`. The R6 audit found that
the CCITT fix and some probe hooks were absent from the older summaries; they
are now recorded explicitly. R6 (2026-12-22) audited clean 0.10.0/0.6.0 etc.
sources under `pdf/spike/results/r6-upgrade-20261221/clean-sources`; the upgrade
was not adopted because it requires the rejected CPU 0.4 line and a large
correctness patch replay. This file continues to describe the production 0.9
line retained in the release.

## Ambiguous embedded TrueType cmap ordering (D49)

- `hayro-font/src/program/cmap.rs` checks format-4 start/end ordering for each
  actual encoding record. Duplicate, overlapping, unsorted or reversed segments
  are unsafe for binary lookup, as are truncated segment arrays. Scans are lazy
  and cached per subtable offset: only a record a lookup actually consults spends
  the shared 65,536-segment budget, so a huge unselected record cannot force a
  valid page to fall back. Budget exhaustion is itself reported unsafe.
- A DMAP delta is the first mapping read-fonts consults for a matching cmap
  record, so an ambiguous delta marks that record unsafe even when the cmap
  subtable is well ordered. Unrelated or well-ordered deltas change nothing.
- Simple embedded TrueType code lookup retains whether it actually consulted an
  unsafe record, including unsuccessful lookups. `OutlineGlyph::has_ambiguous_cmap`
  passes that fact to `SceneDiagnostics::ambiguous_cmap_glyphs`. The existing scene
  cache gate rejects the page with `ambiguous embedded font cmap`; RoutingEngine
  uses independent MuPDF on the same request, including the first shared request.
- Clipping-only text (Tr 7) paints nothing but builds the page clip from the same
  outlines before the interpreter reports `DrawMode::Invisible`. Invisible runs
  therefore contribute the cmap signal (and nothing else) so a wrong clip cannot
  be cached; invisible text is not treated as missing ink.
- Font bytes, glyph IDs and Unicode mappings are unchanged. Safe records skipped
  after an earlier successful lookup do not trigger refusal; embedded CID fonts
  using direct CID-to-GID mapping do not consult this cmap. Do not replace this
  signal with load failure: that can silently select a standard substitute font.
- Do not normalize all malformed tables to first-segment-wins without a new
  independent oracle: the complete HEPR duplicate fixture agrees with that rule,
  but the complete unsorted/overlapping fixture does not under product MuPDF.
- Complete downstream regressions are engine `font_format4_oracle` and scene
  `text_semantics` (Type1/Type3 ToUnicode placeholder CIDSystemInfo). The latter
  needs no parser change: invalid optional metadata was already ignored.

## Character source lengths and substitution

- `hayro-cmap/src/lib.rs` and `parse.rs` retain source byte lengths in BF mappings,
  including range arrays, incremented destinations, and inherited CMaps.
  `lookup_bf_string_with_len(code, byte_len)` does not search another source length.
  Built-in Adobe UCS2 maps use two-byte CID keys. Codespaces use per-byte rectangle
  checks, and Identity maps consume two bytes.
- `hayro-font` keeps its legacy code-only APIs and adds `*_with_len` entry points
  for glyph selection, Unicode, advances, vertical origins, and PDF width stretch.
  `OutlineGlyph` carries the source length. The actual interpreter text path uses
  these entry points so `<01>` and `<0001>` can have different CIDs, text, and widths.
- A system substitute maps known Unicode to its own glyph IDs. Unmapped CIDs are
  never treated as substitute GIDs. Multiple-codepoint sequences are preserved;
  only single characters and base-plus-variation-selector sequences select one
  substitute glyph. Format-14 variants precede base glyphs.
- `FallbackFontQuery.required_unicode` requests a font for a missing character.
  `FallbackFontQuery::new_with_descriptor` reads `/FontDescriptor` for the visible
  name, family, weight, stretch, and flags instead of the structural Type0 parent.
  Non-embedded Type0 glyphs can switch font programs individually. Successful and
  unsuccessful character lookups are cached. The glyph identifier and drawing
  program follow the selected substitute; text and advance retain PDF semantics.
- `kitab-pdf-scene/src/fonts.rs` owns system bytes, retains TTC face indices,
  indexes normalized family/PostScript names, validates actual cmap coverage,
  and searches other installed faces for a missing character. Rejected candidate
  files are probed without retaining their complete bytes in the owned cache.

## Text and compositing hooks

- `GlyphRun::is_text_extraction_pass` distinguishes the second stroke callback in
  fill-and-stroke text from a separate text-show operator. Do not deduplicate
  identical text by position.
- Text-show begin/end device hooks apply a soft mask once to overlapping glyphs.
  `begin_text_show_with_blend` also carries the show's blend mode; the scene device
  wraps both callbacks of fill-and-stroke text in one group, matching MuPDF's single
  source composite instead of blending a fill and a stroke separately.
  Visible Type3 text replays once; its CharProc supplies the drawing semantics.
- ActualText begin/end scopes and interpretation warnings are forwarded to scene
  diagnostics. Incomplete scenes are rejected before engine or texture caching.
- The compatible `Device::push_transparency_group_with_isolation` default delegates
  to the old hook. Form interpretation passes `/I` and reports `/K true` and
  unsupported group blending color spaces through
  `InterpreterWarning::UnsupportedTransparencyGroup`.
- Scene groups retain all 16 PDF blend modes and alpha-one isolation. Masks affect
  the composited source before it blends with the surrounding backdrop.
  Non-isolated groups whose direct contents use non-Normal blending, knockout
  groups, non-RGB blending spaces, Type3 external non-Normal blend and masked text
  with non-Normal blend are deliberately diagnosed for independent page rendering.
- GPU soft masks still use the exact CPU path. Vello 0.12 does not correctly blend
  inside clip layers, so surviving clips with non-Normal blend return `BlendClip`
  rather than caching an incorrect texture. A safely hoisted clip need not block
  GPU rendering of a tile.

## Upgrade gates

Use release/offline product tests, particularly scene `cmap_source_lengths`,
`font_cmap_edges`, `font_descriptor_queries`, `font_variation_extra`, `font_fallback`,
and engine `glyph_fallback`, `glyph_routing_extra`, `glyph_softmask_oracle`,
`blend_oracle`, `blend_text_oracle`.
GPU `blend_modes` checks actual blend pixels and the clip refusal/hoisting policy.
The independent MuPDF oracle bypasses RoutingEngine and display contrast so
fallbacks cannot hide an incorrect PageScene.

`spike/validate_d46.mjs` in the parent PDF project captures the full product,
UI/core, HEP, tool, and example gates, then builds the portable application.

## Cross-page decoded streams and parsed outline fonts (D114)

- `hayro-syntax/src/xref.rs` owns a document-scoped decoded-stream LRU
  (`DecodedStreamCache`, 16 MiB budget, 4096 entries, 4 MiB maximum entry). Keys include the
  object number and generation. `Stream::decoded_data` consults it after the
  existing image-filter rejection and only when decoding owns its bytes; empty
  results are not cached. A hit returns the same bytes as a new decode. The LRU
  order is refreshed on hits; stale queue records are compacted once they
  outnumber live entries and discarded during eviction. `Pdf::new_with_password`
  assigns a process-unique `instance_id`.
- `hayro-font` caches fully parsed Type1/TrueType/Type0 outline fonts in a
  process-wide LRU (`ParsedFontCache`, 48 MiB and 512 entries, 24 MiB maximum
  entry). The key is the document instance id plus the font dict's identity,
  font-resolver pointer, and CMap-resolver pointer. Type3 fonts are never cached
  because they borrow their parent interpreter context. Owned font internals use
  `Arc`/`Mutex` rather than `Rc`/`RefCell`; fallback lookups never hold a lock
  across a resolver call. `FontCache::new` keeps the local-only behavior;
  `new_for_document` enables sharing across interpreter instances. The use
  queue is bounded/compacted on heavy hits and releasing a closed document drops
  both its entries and stale queue records.
- `kitab-pdf-scene` creates interpreter caches with the PDF document id and uses
  process-static font/CMap resolvers in `interpreter_settings` so resolver
  identity stays stable across pages. `kitab-engine-pdf::Doc::drop` releases that
  document's parsed fonts. `parsed_font_cache_stats`, `glyph_cache_stats`, and
  their clear/release helpers back the D114 probe and regression tests.
- Both caches are performance-only: scene items, skipped operators, and
  diagnostics must match cold compiles. The GPU probe and scene tests
  `glyph_outline_cache` and `parsed_font_cache` cover hit reuse, eviction bounds,
  document isolation, and exact scene equality.
