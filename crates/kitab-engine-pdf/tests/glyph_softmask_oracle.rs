//! Generated PDFs compared with an independent MuPDF renderer.
//!
//! The native side deliberately bypasses RoutingEngine and display contrast: a
//! fallback or a coverage curve must not hide an incorrect PageScene. Outline
//! comparisons use interiors that are opaque in both unmasked controls, avoiding
//! font-substitution and antialiasing differences at glyph edges.

use kitab_core::{Bitmap, RenderRequest};
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::device::compile_page;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn stream(dictionary: &str, content: &str) -> Vec<u8> {
    format!(
        "<< {dictionary} /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
    .into_bytes()
}

fn fixture(content: &str, charproc: &str) -> Vec<u8> {
    let resources = "<< /Font << /F1 5 0 R /T3 7 0 R >> \
        /ExtGState << \
          /Mask << /SMask << /S /Luminosity /G 6 0 R >> >> \
          /InnerMask << /SMask << /S /Luminosity /G 9 0 R >> >> \
          /Half << /ca 0.5 /CA 0.5 >> \
          /NoMask << /SMask /None >> >> >>";
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] \
             /Resources {resources} /Contents 4 0 R >>"
        )
        .into_bytes(),
        stream("", content),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
          /FirstChar 72 /LastChar 72 /Widths [722] >>"
            .to_vec(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 100 80] \
             /Group << /S /Transparency /CS /DeviceGray >> /Resources << >>",
            "0.5 g 0 0 100 80 re f",
        ),
        format!(
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 700 700] \
             /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /H 8 0 R >> \
             /Encoding << /Type /Encoding /Differences [72 /H] >> \
             /FirstChar 72 /LastChar 72 /Widths [700] /Resources {resources} >>"
        )
        .into_bytes(),
        stream("", charproc),
        stream(
            "/Type /XObject /Subtype /Form /BBox [-10000 -10000 10000 10000] \
             /Group << /S /Transparency /CS /DeviceGray >> /Resources << >>",
            "0.25 g -10000 -10000 20000 20000 re f",
        ),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (index, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        bytes.extend_from_slice(object);
        bytes.extend_from_slice(b"\nendobj\n");
    }
    let xref = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    bytes
}

struct TestPdf {
    bytes: Vec<u8>,
    path: PathBuf,
}

impl TestPdf {
    fn new(name: &str, content: &str, charproc: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let bytes = fixture(content, charproc);
        let path = std::env::temp_dir().join(format!(
            "kitab-glyph-softmask-oracle-{}-{}-{name}.pdf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, &bytes).expect("write generated oracle fixture");
        if let Some(directory) = std::env::var_os("KITAB_GLYPH_ORACLE_DUMP") {
            let directory = PathBuf::from(directory);
            std::fs::create_dir_all(&directory).expect("oracle dump directory");
            std::fs::write(directory.join(format!("{name}.pdf")), &bytes)
                .expect("export generated oracle fixture");
        }
        Self { bytes, path }
    }

    fn native(&self) -> Bitmap {
        let pdf = Pdf::new(self.bytes.clone()).expect("native opens generated PDF");
        let (scene, skipped) = compile_page(&pdf, 0).expect("compile generated PDF");
        assert_eq!(skipped, 0, "oracle fixtures only use supported drawing");
        let pixmap = render_scene(&scene, &SceneOptions::default());
        let mut bgra = pixmap.data_as_u8_slice().to_vec();
        for pixel in bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        Bitmap {
            width: u32::from(pixmap.width()),
            height: u32::from(pixmap.height()),
            bgra,
        }
    }

    fn mupdf(&self) -> Bitmap {
        let engine = MupdfEngine::new(1);
        let (document, _) = engine
            .open(&self.path, None)
            .expect("MuPDF opens generated PDF");
        let result = engine.render(
            document,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        );
        engine.close(document);
        result
            .expect("MuPDF rasterizes fixture")
            .expect("MuPDF bitmap")
    }
}

impl Drop for TestPdf {
    fn drop(&mut self) {
        // Only remove the uniquely named temporary file this instance created.
        let _ = std::fs::remove_file(&self.path);
    }
}

fn pixel(bitmap: &Bitmap, x: u32, y: u32) -> &[u8] {
    let offset = ((y * bitmap.width + x) * 4) as usize;
    &bitmap.bgra[offset..offset + 4]
}

fn black(bitmap: &Bitmap, x: u32, y: u32) -> bool {
    pixel(bitmap, x, y)[..3].iter().all(|channel| *channel <= 2)
}

fn assert_gray_matches(native: &Bitmap, oracle: &Bitmap, x: u32, y: u32, expected: u8) {
    let actual = pixel(native, x, y);
    let reference = pixel(oracle, x, y);
    assert!(
        reference[..3]
            .iter()
            .all(|value| value.abs_diff(expected) <= 3),
        "MuPDF must establish the intended fixture result at ({x},{y}): {reference:?}, expected {expected}"
    );
    assert!(
        actual
            .iter()
            .zip(reference)
            .all(|(a, b)| a.abs_diff(*b) <= 3),
        "native differs from independent MuPDF at ({x},{y}): native={actual:?}, MuPDF={reference:?}"
    );
}

fn assert_half_masked_interiors(name: &str, text: &str, charproc: &str) {
    let plain = TestPdf::new(&format!("{name}-plain"), text, charproc);
    let masked = TestPdf::new(
        &format!("{name}-masked"),
        &format!("/Mask gs {text}"),
        charproc,
    );
    let controls = [plain.native(), plain.mupdf()];
    let actual = masked.native();
    let oracle = masked.mupdf();
    assert_eq!((actual.width, actual.height), (oracle.width, oracle.height));
    let mut compared = 0;
    for y in 1..actual.height - 1 {
        for x in 1..actual.width - 1 {
            let stable = controls.iter().all(|bitmap| {
                (y - 1..=y + 1).all(|yy| (x - 1..=x + 1).all(|xx| black(bitmap, xx, yy)))
            });
            if stable {
                compared += 1;
                assert_gray_matches(&actual, &oracle, x, y, 128);
            }
        }
    }
    assert!(
        compared > 20,
        "{name} must contain shared opaque glyph interiors"
    );
}

fn assert_two_drawings_overlap(text: &str, charproc: &str) {
    let pdf = Pdf::new(fixture(text, charproc)).expect("overlap fixture opens");
    let (scene, skipped) = compile_page(&pdf, 0).expect("overlap fixture compiles");
    assert_eq!(skipped, 0);
    let bounds: Vec<_> = scene
        .items
        .iter()
        .filter(|item| {
            matches!(
                item,
                kitab_pdf_scene::Item::Glyph { .. } | kitab_pdf_scene::Item::Fill { .. }
            )
        })
        .map(|item| kitab_pdf_scene::item_bounds(item).expect("glyph geometry has bounds"))
        .collect();
    assert_eq!(bounds.len(), 2, "the fixture must draw exactly two glyphs");
    let a = bounds[0];
    let b = bounds[1];
    assert!(
        [a.x0 - b.x0, a.y0 - b.y0, a.x1 - b.x1, a.y1 - b.y1]
            .iter()
            .all(|difference| difference.abs() < 0.0001),
        "TJ must return to the original glyph position: {a:?} vs {b:?}"
    );
}

const SHAPE: &str = "700 0 0 0 700 700 d1 0 0 700 700 re f";

#[test]
fn tr2_fill_and_stroke_share_one_soft_mask_like_mupdf() {
    assert_half_masked_interiors(
        "outline-tr2",
        "0 g 0 G 2 w BT /F1 40 Tf 2 Tr 20 20 Td (H) Tj ET",
        SHAPE,
    );
}

#[test]
fn overlapping_outline_glyphs_in_one_tj_share_one_soft_mask_like_mupdf() {
    // Positive TJ adjustment cancels H's 722/1000-em advance.
    // A larger glyph leaves enough opaque interior for the 3x3 sampling gate.
    let text = "0 g BT /F1 64 Tf 20 12 Td [(H) 722 (H)] TJ ET";
    assert_two_drawings_overlap(text, SHAPE);
    assert_half_masked_interiors("outline-overlap", text, SHAPE);
}

#[test]
fn type3_d1_overlapping_charproc_primitives_share_one_soft_mask_like_mupdf() {
    assert_half_masked_interiors(
        "type3-d1-primitives",
        "0 g BT /T3 40 Tf 20 20 Td (H) Tj ET",
        "700 0 0 0 700 700 d1 0 0 700 700 re f 0 0 700 700 re f",
    );
}

#[test]
fn type3_d0_overlapping_charproc_primitives_share_one_soft_mask_like_mupdf() {
    assert_half_masked_interiors(
        "type3-d0-primitives",
        "0 g BT /T3 40 Tf 20 20 Td (H) Tj ET",
        "700 0 d0 0 g 0 0 700 700 re f 0 0 700 700 re f",
    );
}

#[test]
fn overlapping_type3_glyphs_in_one_tj_share_one_soft_mask_like_mupdf() {
    let text = "0 g BT /T3 40 Tf 20 20 Td [(H) 700 (H)] TJ ET";
    assert_two_drawings_overlap(text, SHAPE);
    assert_half_masked_interiors("type3-overlap", text, SHAPE);
}

#[test]
fn type3_visible_modes_replay_once_and_do_not_add_a_text_clip() {
    for mode in 0..8 {
        let fixture = TestPdf::new(
            &format!("type3-mode-{mode}"),
            &format!(
                "0 g 1 G BT /T3 40 Tf {mode} Tr 20 20 Td (H) Tj ET \
                 0 g 70 20 20 40 re f"
            ),
            "700 0 d0 /Half gs 0 g 0 0 700 700 re f",
        );
        let actual = fixture.native();
        let oracle = fixture.mupdf();
        let expected = if mode == 3 || mode == 7 { 255 } else { 128 };
        assert_gray_matches(&actual, &oracle, 30, 40, expected);
        assert_gray_matches(&actual, &oracle, 80, 40, 0);
    }
}

#[test]
fn type3_stroke_mode_keeps_the_nonstroking_glyph_paint_like_mupdf() {
    let fixture = TestPdf::new(
        "type3-stroke-paint",
        "0 g 1 G BT /T3 40 Tf 1 Tr 20 20 Td (H) Tj ET",
        SHAPE,
    );
    assert_gray_matches(&fixture.native(), &fixture.mupdf(), 30, 40, 0);
}

#[test]
fn a_different_mask_set_inside_a_type3_glyph_still_composes_with_the_text_mask() {
    let fixture = TestPdf::new(
        "type3-inner-mask",
        "/Mask gs 0 g BT /T3 40 Tf 20 20 Td (H) Tj ET",
        "700 0 d0 /InnerMask gs 0 g 0 0 700 700 re f",
    );
    // The inherited text mask is 1/2, the glyph's own different mask is 1/4.
    assert_gray_matches(&fixture.native(), &fixture.mupdf(), 30, 40, 223);
}

#[test]
fn ending_a_text_mask_scope_does_not_mask_following_unmasked_paths() {
    let fixture = TestPdf::new(
        "text-mask-close",
        "/Mask gs 0 g BT /T3 40 Tf 20 20 Td (H) Tj ET \
         /NoMask gs 0 g 70 20 20 40 re f",
        SHAPE,
    );
    let actual = fixture.native();
    let oracle = fixture.mupdf();
    assert_gray_matches(&actual, &oracle, 30, 40, 128);
    assert_gray_matches(&actual, &oracle, 80, 40, 0);
}
