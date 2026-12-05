# Vello 0.12.0 local patches

These directories retain the published `vello` and `vello_encoding` 0.12.0 sources and their licenses. The workspace selects them with `[patch.crates-io]`; the machine-wide Cargo registry is not modified.

The PDF deep-zoom path needs two image-atlas corrections:

- `vello_encoding/src/image_cache.rs`: under allocation pressure, entries unused by the current resolve may be evicted immediately. Previous submitted renders are ordered before the new image uploads on the same queue; images referenced by the current resolve remain pinned. This avoids two extra generations of residency blocking successive large images.
- `vello_encoding/src/resolve.rs`: expose the number of images whose allocation failed, and clear that state on the solid-only fast path.
- `vello/src/lib.rs`: return `Error::ImageAtlasFull` from synchronous and asynchronous renders when an image is missing. Submit the recording first so uploaded resources and resolver state stay synchronized; callers must discard incomplete output. The PDF engine then takes its existing CPU fallback and cannot cache a successful white texture.

Regression coverage: `vello_encoding` image-cache unit tests, `crates/kitab-render-gpu/tests/atlas_pressure.rs`, and `crates/kitab-render-gpu/tests/deep_zoom_images.rs`.

Revisit these patches when upgrading Vello. Keep the pressure, failure-recovery, and consecutive-render tests when replacing either implementation.
