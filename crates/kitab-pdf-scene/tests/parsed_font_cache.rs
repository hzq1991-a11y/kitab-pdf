//! D114: parsed outline fonts are reused across interpreter invocations for the
//! same PDF document, keyed by document identity, bounded, and scene-preserving.
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::{clear_parsed_font_cache, parsed_font_cache_stats, release_document_fonts};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf")
        .join(name);
    path.is_file().then_some(path)
}

#[test]
fn parsed_font_cache_is_document_scoped_and_scene_preserving() {
    let Some(path) = fixture("01-text-outline.pdf") else {
        return;
    };
    let data = std::fs::read(&path).unwrap();

    clear_parsed_font_cache();
    let pdf_a = Pdf::new(data.clone()).unwrap();
    let (a0, _a0_skipped, _a0_info) = compile_page_at(&pdf_a, 0, 2.0).unwrap();
    let after_a0 = parsed_font_cache_stats();
    assert!(
        after_a0.inserts > 0,
        "page 0 should parse at least one outline font: {after_a0:?}"
    );
    assert_eq!(after_a0.entries as u64, after_a0.inserts);

    let (a1_cold, a1_skipped, a1_info) = compile_page_at(&pdf_a, 1, 2.0).unwrap();
    let after_a1 = parsed_font_cache_stats();
    assert!(
        after_a1.hits > after_a0.hits,
        "page 1 should reuse fonts parsed for page 0: {after_a0:?} -> {after_a1:?}"
    );

    // Recompiling page 1 must hit cached parsed fonts and produce the exact same scene.
    let (a1_warm, a1_skipped_warm, a1_info_warm) = compile_page_at(&pdf_a, 1, 2.0).unwrap();
    let after_warm = parsed_font_cache_stats();
    assert!(
        after_warm.hits > after_a1.hits,
        "warm page 1 compile did not reuse parsed fonts: {after_a1:?} -> {after_warm:?}"
    );
    assert_eq!(
        after_warm.inserts, after_a1.inserts,
        "all outline fonts of page 1 were already parsed: {after_a1:?} -> {after_warm:?}"
    );
    assert_eq!(a1_warm, a1_cold, "cached parsed fonts changed page 1");
    assert_eq!(a1_skipped_warm, a1_skipped);
    assert_eq!(a1_info_warm.diagnostics, a1_info.diagnostics);

    // A different PDF document must never see document A's parsed fonts, even for
    // identical bytes, and its cold scene must match A's warm scene exactly.
    let pdf_b = Pdf::new(data).unwrap();
    assert_ne!(pdf_a.instance_id(), pdf_b.instance_id());
    let (b1_cold, b1_skipped, b1_info) = compile_page_at(&pdf_b, 1, 2.0).unwrap();
    let after_b = parsed_font_cache_stats();
    assert!(
        after_b.inserts > after_warm.inserts,
        "document B must populate its own parsed fonts: {after_warm:?} -> {after_b:?}"
    );
    assert_eq!(a1_cold, b1_cold, "cross-document font cache changed page 1");
    assert_eq!(a1_skipped, b1_skipped);
    assert_eq!(a1_info.diagnostics, b1_info.diagnostics);
    assert!(!a0.items.is_empty());

    // Closing a document releases its entries immediately.
    release_document_fonts(pdf_a.instance_id());
    let after_release_a = parsed_font_cache_stats();
    assert!(after_release_a.entries < after_b.entries);
    release_document_fonts(pdf_b.instance_id());
    let after_release_b = parsed_font_cache_stats();
    assert_eq!(after_release_b.entries, 0);
    assert_eq!(after_release_b.bytes, 0);
}
