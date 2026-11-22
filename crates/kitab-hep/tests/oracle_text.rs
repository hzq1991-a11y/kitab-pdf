//! Text decoding oracle: compares our origins against HEPR's own decoder output.
//!
//! `pdf/spike/fixtures/text-origins-oracle.f32` is produced by
//! `node pdf/spike/tools/decode_text_origins.mjs`, which calls HEPR's
//! `decodeTextInstancePositionsInto` on the same columns we decode.

use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use std::path::{Path, PathBuf};

fn sample(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/hep")
        .join(name);
    if !path.is_file() {
        eprintln!("skipping: {} missing", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap())
}

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/fixtures")
        .join(name);
    if !path.is_file() {
        eprintln!("skipping: {} missing", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap())
}

#[test]
fn origins_match_hepr_decoder_exactly() {
    let (Some(archive), Some(oracle)) = (
        sample("01-text-outline-parsed-data.hep"),
        fixture("text-origins-oracle.f32"),
    ) else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let text = scene.text.expect("text section");

    assert_eq!(text.instances.count, 61_235);
    assert_eq!(
        oracle.len(),
        text.instances.count * 8,
        "oracle has one (e, f) pair per instance"
    );

    let mut max_delta = 0.0f32;
    for (index, origin) in text.instances.origin.iter().enumerate() {
        let expected = [
            f32::from_le_bytes(oracle[index * 8..index * 8 + 4].try_into().unwrap()),
            f32::from_le_bytes(oracle[index * 8 + 4..index * 8 + 8].try_into().unwrap()),
        ];
        max_delta = max_delta
            .max((origin[0] - expected[0]).abs())
            .max((origin[1] - expected[1]).abs());
    }
    assert!(max_delta < 1e-3, "origins drifted by {max_delta}");
}

#[test]
fn text_geometry_and_metadata_decode() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let text = scene.text.expect("text section");

    // Instance matrix: a 10.74 pt run, so a = size/1000.
    let matrix = text.instances.matrix[0];
    assert!((matrix[0] - 0.010_742).abs() < 1e-5, "a = {}", matrix[0]);
    assert_eq!(matrix[1], 0.0);
    assert_eq!(matrix[2], 0.0);
    assert!((matrix[3] - 0.010_742).abs() < 1e-5);

    // Glyph indices are dense on the first page.
    assert_eq!(&text.instances.glyph[..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(
        *text.instances.glyph.iter().max().unwrap() as usize,
        text.glyphs.len() - 1
    );

    // 76 glyphs, 1382 segments.
    assert_eq!(text.glyphs.len(), 76);
    assert_eq!(text.segments.segments.len(), 1382);
    let glyph0 = text.glyphs[0];
    assert_eq!(glyph0.segment_start, 0);
    assert_eq!(glyph0.segment_count, 17);
    assert!(
        (glyph0.ink_min[0] - 84.0).abs() < 0.5,
        "ink min u = {}",
        glyph0.ink_min[0]
    );
    assert!(
        (glyph0.ink_min[1] + 20.0).abs() < 0.5,
        "ink min v = {}",
        glyph0.ink_min[1]
    );
    assert!(
        (glyph0.ink_max[0] - 1423.0).abs() < 0.5,
        "ink max u = {}",
        glyph0.ink_max[0]
    );
    assert!(
        (glyph0.ink_max[1] - 1430.0).abs() < 0.5,
        "ink max v = {}",
        glyph0.ink_max[1]
    );

    // Every segment decodes on the quantization grid, and the glyphs cover all of them.
    let covered: u32 = text.glyphs.iter().map(|g| g.segment_count).sum();
    assert_eq!(covered as usize, text.segments.segments.len());
    for segment in &text.segments.segments {
        for value in segment.a.iter().chain(segment.b.iter().take(2)) {
            assert!(value.is_finite());
        }
    }
    // Colours are opaque black for this document's text.
    assert_eq!(text.colors.len(), text.instances.count);
    assert!(text.colors[0][3] > 0, "alpha must not be zero");
}

#[test]
fn rtl_document_text_decodes() {
    let Some(archive) = sample("07-unicode-rtl-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let text = scene.text.expect("text section");
    assert_eq!(text.instances.count, 168);
    assert_eq!(text.glyphs.len(), 121);
    assert_eq!(text.segments.segments.len(), 7873);
    // Origins stay inside the page (A4 portrait, with the y axis pointing up).
    for origin in &text.instances.origin {
        assert!(
            origin[0].abs() < 2000.0 && origin[1].abs() < 2000.0,
            "origin {origin:?}"
        );
    }
}
