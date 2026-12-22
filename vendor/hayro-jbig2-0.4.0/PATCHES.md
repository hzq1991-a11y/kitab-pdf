# D81 local JBIG2 output patch

Upstream: hayro-jbig2 0.4.0, registry checksum `eb5c7f3a4eb551c2bb7fa16e268f728d4bc2a5c9b090554b8dc0ee2503fb5840`.
License: Apache-2.0 OR MIT; both upstream license files are retained.

The production D81 change adds the optional
`Decoder::push_packed_row(&[u32], u32) -> bool` callback in `src/lib.rs` and
dispatches it before the existing pixel output loop; the default returns false
without consuming output and existing receivers keep their original callbacks.
The caller still issues exactly one `next_line()` for each row.

Packed words contain MSB-first pixels (1 means black). Only `width` bits are valid.
The callback is intentionally coupled to this version's internal u32 word format;
revisit the API if upstream changes the bitmap word type.

No entropy, region, dictionary, or arithmetic decoder changes on the default
feature path.

## Opt-in diagnostic hooks (not enabled by the application)

The local vendor tree also includes older single-threaded probe instrumentation.
`Cargo.toml` defines `decode-timing = ["std"]` and
`decode-replay = ["std"]`; neither feature is enabled by the product workspace.
The default decoder therefore follows the original callback path (with the D81
packed-row addition), while these files are retained for reproducible profiling:

- `src/decode_timing.rs` + `src/arithmetic_decoder.rs`, `src/decode/generic.rs`,
  `src/decode/generic_refinement.rs`: feature-gated coarse timers and row/context
  counters. Timings are separate experiments, not additive production shares.
- `src/decode/generic_replay.rs` (+ `src/bitmap.rs`, `src/decode/generic.rs`,
  `src/decode/generic_refinement.rs`, `src/lib.rs` exports): opt-in bounded
  template-0 offline replay. It captures real invocations only after an explicit
  probe calls `replay_reset()`; the application never enables or calls it.

These hooks depend on this version's internal bitmap/arithmetic-decoder layout.
They are late additions to the patch inventory (documented during R6), not new
production behavior and not a claim that a registry source has them. Replaying
this directory or upgrading must explicitly keep or retire each hook; do not
bulk-overwrite it with 0.5.0. R6 evaluated 0.5.0/0.6.0 clean sources and did not
adopt the upgrade.
