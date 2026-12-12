//! A rejected native scene must use the independent renderer on the very first
//! byte or shared render request, including subsequent tile requests.
use kitab_core::{RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new(content: &str, font: &str) -> Self {
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] /Resources << /Font << /F 5 0 R >> /ExtGState << /M << /BM /Multiply >> >> >> /Contents 4 0 R >>".to_vec(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes(),
            font.as_bytes().to_vec(),
        ];
        Self::from_objects(objects)
    }

    /// A tiling pattern is still beyond the native scene bridge. It must be
    /// diagnosed as a skipped drawing operation rather than rendered blank.
    fn unsupported_pattern() -> Self {
        let paint = "/Pattern cs /P scn 0 0 100 80 re f";
        let pattern = "0 0 1 rg 0 0 5 5 re f 1 0 0 rg 5 5 5 5 re f";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 80] /Resources << /Pattern << /P 6 0 R >> >> /Contents 4 0 R >>".to_vec(),
            format!("<< /Length {} >>\nstream\n{paint}\nendstream", paint.len()).into_bytes(),
            b"<< >>".to_vec(),
            format!(
                "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
                 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Resources << >> /Length {} >>\n\
                 stream\n{pattern}\nendstream",
                pattern.len()
            )
            .into_bytes(),
        ];
        Self::from_objects(objects)
    }

    fn from_objects(objects: Vec<Vec<u8>>) -> Self {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![0];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            bytes.extend_from_slice(object);
            bytes.extend_from_slice(b"\nendobj\n");
        }
        let xref = bytes.len();
        bytes.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes(),
        );
        for offset in &offsets[1..] {
            bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF",
                offsets.len()
            )
            .as_bytes(),
        );
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kitab-glyph-fallback-{}-{}.pdf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, bytes).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn request() -> RenderRequest {
    RenderRequest {
        page: 0,
        scale: 1.0,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

#[test]
fn unsupported_first_render_and_later_tiles_match_the_independent_renderer() {
    let input = Fixture::unsupported_pattern();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let oracle = MupdfEngine::new(1);
    let (doc, _) = routed.open(&input.0, None).unwrap();
    let (reference, _) = oracle.open(&input.0, None).unwrap();
    for req in [
        request(),
        RenderRequest {
            tile: Some(TilePx {
                x: 10,
                y: 8,
                w: 60,
                h: 60,
            }),
            ..request()
        },
        request(),
    ] {
        let actual = routed.render(doc, req).unwrap().unwrap();
        let expected = oracle.render(reference, req).unwrap().unwrap();
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        assert_eq!(
            actual.bgra, expected.bgra,
            "the first diagnosed request must already be complete"
        );
    }
    routed.close(doc);
    oracle.close(reference);
}

#[test]
fn unsupported_shared_request_uses_the_same_complete_page() {
    let input = Fixture::unsupported_pattern();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let oracle = MupdfEngine::new(1);
    let (doc, _) = routed.open(&input.0, None).unwrap();
    let (reference, _) = oracle.open(&input.0, None).unwrap();
    let actual = routed.render_shared(doc, request()).unwrap().unwrap();
    let expected = oracle.render(reference, request()).unwrap().unwrap();
    let kitab_core::Rendered::Bytes(actual) = actual else {
        panic!("a diagnosed native scene must not publish a GPU texture");
    };
    assert_eq!(actual.bgra, expected.bgra);
    routed.close(doc);
    oracle.close(reference);
}

#[test]
fn routed_shared_fallback_keeps_demand_checks_on_the_actual_worker() {
    use std::sync::{Arc, atomic::AtomicBool};

    let input = Fixture::unsupported_pattern();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, _) = routed.open(&input.0, None).unwrap();
    // Diagnose the native scene before testing the same fallback path used by
    // later requests on a page with a missing glyph outline.
    assert!(routed.render_shared(doc, request()).unwrap().is_some());
    for tile in [
        None,
        Some(TilePx {
            x: 10,
            y: 8,
            w: 60,
            h: 60,
        }),
    ] {
        let caller = std::thread::current().id();
        let checked_on_worker = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&checked_on_worker);
        let result = routed
            .render_shared_when(
                doc,
                RenderRequest { tile, ..request() },
                Arc::new(move || {
                    let on_caller = std::thread::current().id() == caller;
                    if !on_caller {
                        observed.store(true, Ordering::Release);
                    }
                    on_caller
                }),
            )
            .unwrap();
        assert!(
            result.is_none(),
            "the router must not leave obsolete fallback work running"
        );
        assert!(checked_on_worker.load(Ordering::Acquire));
        assert!(!routed.rendering());
    }
    routed.close(doc);
}

#[test]
fn native_rejects_an_incomplete_scene_and_remembers_why() {
    let input = Fixture::unsupported_pattern();
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&input.0, None).unwrap();
    assert_eq!(engine.fallback_reason(doc, 0), None);
    for _ in 0..2 {
        let error = engine.render(doc, request()).unwrap_err();
        assert!(error.contains("requires fallback"), "{error}");
        assert_eq!(
            engine.fallback_reason(doc, 0),
            Some("unsupported drawing operation")
        );
    }
    engine.close(doc);
}

#[test]
fn broken_type3_program_is_diagnosed_instead_of_returning_a_blank_success() {
    let input = Fixture::new(
        "BT /F 40 Tf 20 15 Td (H) Tj ET",
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 700 700] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << >> /Encoding << /Type /Encoding /Differences [72 /H] >> /FirstChar 72 /LastChar 72 /Widths [700] /Resources << >> >>",
    );
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&input.0, None).unwrap();
    assert!(engine.render(doc, request()).is_err());
    assert_eq!(
        engine.fallback_reason(doc, 0),
        Some("invalid Type3 glyph program")
    );
    engine.close(doc);
}
