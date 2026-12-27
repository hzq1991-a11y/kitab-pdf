//! D114: repeated page compiles reuse decoded glyph outlines without changing
//! the recorded scene or its diagnostics.
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{Item, clear_glyph_cache, glyph_cache_stats};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf")
        .join(name);
    path.is_file().then_some(path)
}

#[test]
fn cached_outlines_reproduce_the_cold_scene_exactly() {
    let Some(path) = fixture("01-text-outline.pdf") else {
        return;
    };
    let pdf = Pdf::new(std::fs::read(&path).unwrap()).unwrap();

    clear_glyph_cache();
    let (cold, cold_skipped, cold_info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    let cold_cache = glyph_cache_stats();
    assert!(
        cold_cache.misses > 0,
        "expected glyph decodes on a cold page"
    );
    assert!(
        cold_cache.hits > 0,
        "expected repeated outlines within the page: {cold_cache:?}"
    );
    assert!(
        cold_cache.inserts > 0,
        "no outline was inserted: {cold_cache:?}"
    );
    assert_eq!(cold_cache.entries as u64, cold_cache.inserts);
    assert!(cold_cache.bytes > 0);

    let (warm, warm_skipped, warm_info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    let warm_cache = glyph_cache_stats();
    assert_eq!(cold, warm, "cached outlines changed the recorded page");
    assert_eq!(cold_skipped, warm_skipped);
    assert_eq!(cold_info.diagnostics, warm_info.diagnostics);
    assert!(
        warm_cache.misses == cold_cache.misses,
        "a warm recompile should not decode any outline again: {cold_cache:?} -> {warm_cache:?}"
    );
    assert_eq!(
        warm_cache.hits - cold_cache.hits,
        cold_cache.misses + cold_cache.hits,
        "every glyph lookup on the warm pass must hit the cache"
    );
    assert_eq!(warm_cache.entries, cold_cache.entries);
    assert_eq!(warm_cache.bytes, cold_cache.bytes);
    assert_eq!(warm_cache.evictions, 0);

    // Repeated glyphs point at one immutable outline rather than cloning a
    // fresh BezPath for every occurrence, and cloning the scene preserves it.
    let glyphs: Vec<_> = cold
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Glyph { outline, .. } => Some(outline),
            _ => None,
        })
        .collect();
    assert!(glyphs.len() > 1);
    let unique_arcs = {
        let mut addresses = std::collections::HashSet::new();
        for outline in &glyphs {
            addresses.insert(std::sync::Arc::as_ptr(outline) as usize);
        }
        addresses.len()
    };
    assert!(
        unique_arcs < glyphs.len(),
        "repeated glyphs must share cached outline allocations"
    );
    let cloned = cold.clone();
    let cloned_glyphs: Vec<_> = cloned
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Glyph { outline, .. } => Some(outline),
            _ => None,
        })
        .collect();
    for (original, copy) in glyphs.iter().zip(&cloned_glyphs) {
        assert!(std::sync::Arc::ptr_eq(original, copy));
    }

    // A cold cache must still produce exactly the same scene.
    clear_glyph_cache();
    let (cold_again, _, cold_again_info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(cold, cold_again);
    assert_eq!(cold_info.diagnostics, cold_again_info.diagnostics);
}
