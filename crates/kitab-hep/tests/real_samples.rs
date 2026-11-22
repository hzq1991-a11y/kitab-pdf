//! Regression tests against the four real `.hep` archives under `pdf/spike/hep`.
//!
//! These pin behaviour that unit tests with synthetic payloads cannot: the exact bytes
//! HEPR 0.2.3 writes (container v1, codec 1, varint clip columns, byte-shuffled
//! matrices). When the samples are absent the test is skipped, so the crate still
//! builds in a clean checkout.

use kitab_hep::container::HepFile;
use kitab_hep::scene::{DecodedScene, Storage};
use std::path::{Path, PathBuf};

fn sample_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/hep")
}

fn load(name: &str) -> Option<(Vec<u8>, HepFile<'static>)> {
    // Leak the bytes so the returned archive can borrow them for a `'static` lifetime;
    // the test process is short-lived and this keeps the helper ergonomic.
    let path = sample_dir().join(name);
    if !path.is_file() {
        return None;
    }
    let bytes: &'static [u8] = Box::leak(std::fs::read(&path).unwrap().into_boxed_slice());
    Some((bytes.to_vec(), HepFile::parse(bytes).unwrap()))
}

#[test]
fn text_document_has_no_geometry_sections() {
    let Some((_, file)) = load("01-text-outline-parsed-data.hep") else {
        eprintln!("skipping: no samples");
        return;
    };
    assert_eq!(file.version(), 1);
    let scene = DecodedScene::load(&file).unwrap();
    assert_eq!(scene.manifest.scene.page_count, 40);
    assert!(scene.manifest.scene.text_glyph_count > 0);
    // A text-only document has no clip paths, draw runs or rasters in these samples.
    assert!(scene.clip_paths.is_none());
    assert!(scene.draw_runs.is_none());
    assert!(scene.raster_layers.is_none());
}

#[test]
fn rtl_document_clip_paths_decode_to_a4_bounds() {
    let Some((_, file)) = load("07-unicode-rtl-parsed-data.hep") else {
        eprintln!("skipping: no samples");
        return;
    };
    let scene = DecodedScene::load(&file).unwrap();
    let clips = scene.clip_paths.expect("clip paths");
    assert_eq!(clips.paths.len(), 3);
    assert_eq!(clips.paths.iter().filter(|p| p.parent.is_some()).count(), 2);
    assert_eq!(clips.edges.len(), 12);
    let mut min = (f32::MAX, f32::MAX);
    let mut max = (f32::MIN, f32::MIN);
    for edge in &clips.edges {
        for (x, y) in [(edge[0], edge[1]), (edge[2], edge[3])] {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
    }
    // A4 in points, with the page-space origin at the top-left.
    assert!((min.0 - 56.0).abs() < 1.0, "min x {}", min.0);
    assert!((min.1 - 56.0).abs() < 1.0, "min y {}", min.1);
    assert!((max.0 - 539.0).abs() < 1.0, "max x {}", max.0);
    assert!((max.1 - 786.0).abs() < 1.0, "max y {}", max.1);
    let runs = scene.draw_runs.expect("draw runs");
    assert_eq!(runs.runs.len(), 1);
    assert_eq!(runs.runs[0].count, 168);
    assert!(runs.runs[0].clip.is_some());
}

#[test]
fn scanned_document_raster_matrices_map_unit_square_to_page() {
    let Some((_, file)) = load("10-scanned-and-images-parsed-data.hep") else {
        eprintln!("skipping: no samples");
        return;
    };
    let scene = DecodedScene::load(&file).unwrap();
    assert_eq!(scene.manifest.scene.page_count, 2);
    let rasters = scene.raster_layers.expect("rasters");
    assert_eq!(rasters.layers.len(), 4);
    assert!(rasters.atlases.is_empty());

    // Full-page scan: 1240x1754 px mapped onto A4 with a y flip.
    let scan = &rasters.layers[0];
    assert_eq!(scan.storage, Storage::Webp);
    assert_eq!((scan.width, scan.height), (1240, 1754));
    assert!(
        (scan.matrix[0] - 595.0).abs() < 1.0,
        "a = {}",
        scan.matrix[0]
    );
    assert!(
        (scan.matrix[3] + 841.6).abs() < 1.0,
        "d = {}",
        scan.matrix[3]
    );
    assert!(scan.matrix[4].abs() < 1.0 && scan.matrix[5].abs() < 1.0);

    // Two inline images on page 2: unit square -> 300x200 pt, stacked downwards.
    for (index, expected_f) in [(1, -100.0f32), (2, -320.0), (3, -540.0)] {
        let layer = &rasters.layers[index];
        assert_eq!((layer.width, layer.height), (300, 200));
        assert_eq!(layer.page_index, 1);
        assert!((layer.matrix[0] - 300.0).abs() < 0.01);
        assert!((layer.matrix[3] + 200.0).abs() < 0.01);
        assert!(
            (layer.matrix[5] - expected_f).abs() < 0.01,
            "layer {index} f = {}",
            layer.matrix[5]
        );
    }
    assert_eq!(rasters.layers[1].storage, Storage::Binary);
}

#[test]
fn draw_run_kinds_match_the_painted_content() {
    let Some((_, file)) = load("10-scanned-and-images-parsed-data.hep") else {
        eprintln!("skipping: no samples");
        return;
    };
    let scene = DecodedScene::load(&file).unwrap();
    let runs = scene.draw_runs.expect("draw runs");
    let kinds: Vec<String> = runs.runs.iter().map(|r| format!("{:?}", r.kind)).collect();
    assert_eq!(kinds, ["Raster", "Text", "Raster"]);
}
