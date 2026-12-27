# Local JBIG2 patches (D81, D82)

Upstream: hayro-syntax 0.9.0, registry checksum `a6ced8279487b029813f6cc05399099fa34df6fa23d8f7b0d41d972c49d5b30d`.
License: Apache-2.0 OR MIT; both upstream license files are retained.

## D81 — packed-row Luma8 output

`src/filter/jbig2.rs` adds a cached std-only switch `KITAB_PDF_JBIG2_LEGACY=1` and
implements the paired hayro-jbig2 packed-row callback for the Luma8 sink.
`src/filter/jbig2_output.rs` expands each packed byte through a 256-entry table; full
words use fixed-size copies. Since the sink initializes every pixel to 255, all-white
words need no writes. Tail pixels are clipped to the row width. Output is PDF gray
(0 black, 255 white), inverse of JBIG2 bits.

Indexed images retain the original BitWriter output and all filter metadata is
unchanged. There are no unsafe operations, timer reads, resolution changes, or
additional full-image buffers.

## D82 — decoded globals reuse

`src/filter/jbig2_globals_cache.rs` keeps the decoded symbol/pattern dictionaries of
recently seen `JBIG2Globals` payloads. Keys are compared **in full**, so a hash
collision cannot serve dictionaries built from different bytes; the cache is an LRU
bounded by six payloads and 8 MiB of raw input. Parsing happens outside the lock, only
successful parses are stored, and a poisoned lock is recovered. The cache is process
wide, so dictionary groups shared by many pages are parsed once instead of per image.
`KITAB_PDF_JBIG2_GLOBALS_CACHE=0` disables it for A/B runs; non-`std` builds keep the
original parse-per-decode path.

Both features are byte-exact: the probe validates every decoded stream against the
previous pixel sink, and the product A/B shows identical page hashes.

## CCITT incomplete known-height rows (local correctness fix)

`src/filter/ccitt.rs` keeps the prefilled fax-white samples when a non-empty
decode ends early with a known positive `/Rows`: `/BlackIs1` selects the white
sample (0xFF when false, 0x00 when true), and the interpreter must still be able
to apply `/Decode` to the full polarity-correct rows. The older code truncated
the output to `decoded_rows` for every error; the fix truncates on error only
when `rows == 0`. The success path for known height is unchanged. Regression
`incomplete_known_height_keeps_polarity_aware_white_padding` checks both
polarities. This was already present in the product vendor source, and is now
listed here explicitly for upgrade/replay (R6, 2026-12-22). Do not replace this
directory with a registry archive.

## D114 — document-scoped decoded-stream cache and document identity

`src/xref.rs` adds `DecodedStreamCache` (16 MiB total, 4096 entries, 4 MiB per entry),
owned by `SomeRepr` through the existing `XRef` `Arc`. `Stream::decoded_data` looks up by
`ObjectIdentifier` after image-filter rejection and returns cached owned bytes;
misses decode once and insert only successful, non-empty owned results. The
cache is LRU with tick-refreshed hits; its use queue is compacted when stale
records dominate and cleaned during eviction, so repeated hits cannot grow
memory without bound. It never caches an oversized entry, and is `no_std`
compatible via `crate::sync`.
`Pdf::new_with_password` assigns a process-unique `instance_id` used by the
font-cache layer in `hayro-font`. Unit tests live in `xref.rs`; the standalone
crate cannot resolve its upstream test-only dependencies offline, so product
coverage is through `kitab-pdf-scene` regression `parsed_font_cache`.

## Tests

The production `jbig2_output.rs` and `jbig2_globals_cache.rs` modules are included
directly by `spike/jbig2-probe/tests/output.rs`, so their tests run offline without the
upstream cryptography test-only dependencies (md5/aes/cbc/sha2).
