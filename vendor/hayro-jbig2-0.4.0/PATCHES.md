# D81 local JBIG2 output patch

Upstream: hayro-jbig2 0.4.0, registry checksum `eb5c7f3a4eb551c2bb7fa16e268f728d4bc2a5c9b090554b8dc0ee2503fb5840`.
License: Apache-2.0 OR MIT; both upstream license files are retained.

Changes from the registry source are limited to `src/lib.rs`: add the optional
`Decoder::push_packed_row(&[u32], u32) -> bool` callback, dispatch it before the
existing pixel output loop, and test row/padding compatibility. The default returns
false without consuming output. Existing receivers keep their original callbacks.
The caller still issues exactly one `next_line()` for each row.

Packed words contain MSB-first pixels (1 means black). Only `width` bits are valid.
The callback is intentionally coupled to this version's internal u32 word format;
revisit the API if upstream changes the bitmap word type.

No entropy, region, dictionary, or arithmetic decoder changes.
