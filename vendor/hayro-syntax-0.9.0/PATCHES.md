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

## Tests

The production `jbig2_output.rs` and `jbig2_globals_cache.rs` modules are included
directly by `spike/jbig2-probe/tests/output.rs`, so their tests run offline without the
upstream cryptography test-only dependencies (md5/aes/cbc/sha2).
