//! D49: complete embedded TrueType PDFs checked against independent MuPDF.
//! Malformed pages are not assumed to follow first-wins: the oracle's comparison
//! with that valid control is recorded separately from the rendering contract.
#[path = "support/format4_font.rs"]
mod format4_font;

use format4_font::{DUPLICATE, FontMode, PAGE_SIZE, UNSORTED_OVERLAP, document};
use kitab_core::{Bitmap, RenderRequest, Rendered, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const EVIDENCE_ENV: &str = "KITAB_FORMAT4_EVIDENCE";
const AMBIGUOUS: &str = "ambiguous embedded font cmap";

struct Fixture(PathBuf);
impl Fixture {
    fn new(name: &str, bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kitab-format4-{name}-{}-{}.pdf",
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

#[derive(Debug)]
struct Difference {
    mean: f64,
    max: u8,
    stable_pixels: usize,
    stable_bad: usize,
    stable_max: u8,
}
impl Difference {
    fn matches(&self) -> bool {
        self.stable_bad == 0 && self.mean <= 2.0
    }
    fn json(&self) -> String {
        format!(
            "{{\"mean\":{:.8},\"max\":{},\"stable_pixels\":{},\"stable_bad\":{},\"stable_max\":{},\"matches\":{}}}",
            self.mean,
            self.max,
            self.stable_pixels,
            self.stable_bad,
            self.stable_max,
            self.matches()
        )
    }
}

fn difference(actual: &Bitmap, expected: &Bitmap) -> Difference {
    assert_eq!(
        (actual.width, actual.height),
        (expected.width, expected.height)
    );
    assert_eq!(actual.bgra.len(), expected.bgra.len());
    let mut total = 0u64;
    let mut max = 0;
    for (&a, &b) in actual.bgra.iter().zip(&expected.bgra) {
        let delta = a.abs_diff(b);
        total += u64::from(delta);
        max = max.max(delta);
    }
    // Erode the oracle's solid ink AND solid background by two device pixels.
    // Comparing only common ink could miss a wrong glyph with a wider outline.
    let (width, height) = (expected.width as usize, expected.height as usize);
    let mut stable_pixels = 0;
    let mut stable_bad = 0;
    let mut stable_max = 0;
    for y in 2..height - 2 {
        for x in 2..width - 2 {
            let offset = (y * width + x) * 4;
            let stable = (y - 2..=y + 2).all(|yy| {
                (x - 2..=x + 2).all(|xx| {
                    let nearby = (yy * width + xx) * 4;
                    (0..4).all(|channel| {
                        expected.bgra[nearby + channel].abs_diff(expected.bgra[offset + channel])
                            <= 1
                    })
                })
            });
            if stable {
                stable_pixels += 1;
                let delta = (0..4)
                    .map(|channel| {
                        actual.bgra[offset + channel].abs_diff(expected.bgra[offset + channel])
                    })
                    .max()
                    .unwrap();
                stable_max = stable_max.max(delta);
                stable_bad += usize::from(delta > 5);
            }
        }
    }
    assert!(
        stable_pixels > width * height / 2,
        "fixture must have stable witnesses"
    );
    Difference {
        mean: total as f64 / actual.bgra.len() as f64,
        max,
        stable_pixels,
        stable_bad,
        stable_max,
    }
}

fn quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t")
    )
}
fn save_png(path: &Path, bitmap: &Bitmap) {
    let mut rgba = bitmap.bgra.clone();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    image::save_buffer(
        path,
        &rgba,
        bitmap.width,
        bitmap.height,
        image::ColorType::Rgba8,
    )
    .unwrap();
}
fn text(engine: &impl DocEngine, doc: kitab_ui::DocHandle, page: u32) -> String {
    engine
        .page_text(doc, page)
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect()
}
fn request(page: u32, scale: f32) -> RenderRequest {
    RenderRequest {
        page,
        scale,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

fn exact_first_request_and_later_tiles(input: &Fixture) {
    // Each branch starts with a fresh routing document: a previous byte render
    // cannot pre-mark the page before testing its very first shared request.
    for shared_first in [false, true] {
        let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
        let oracle = MupdfEngine::new(1);
        let (doc, _) = routed.open(&input.0, None).unwrap();
        let (reference, _) = oracle.open(&input.0, None).unwrap();
        for (index, req) in [
            request(0, 1.0),
            RenderRequest {
                tile: Some(TilePx {
                    x: 18,
                    y: 18,
                    w: 130,
                    h: 68,
                }),
                ..request(0, 1.0)
            },
            request(0, 1.0),
        ]
        .into_iter()
        .enumerate()
        {
            let actual = if shared_first && index == 0 {
                let Rendered::Bytes(bitmap) = routed.render_shared(doc, req).unwrap().unwrap()
                else {
                    panic!("ambiguous font must not publish a GPU texture");
                };
                bitmap
            } else {
                routed.render(doc, req).unwrap().unwrap()
            };
            let expected = oracle.render(reference, req).unwrap().unwrap();
            assert_eq!(
                (actual.width, actual.height),
                (expected.width, expected.height)
            );
            assert_eq!(
                actual.bgra, expected.bgra,
                "first shared={shared_first}, request={index}"
            );
        }
        routed.close(doc);
        oracle.close(reference);
    }
}

fn check_case(
    name: &str,
    segments: &[(u16, u16, u16)],
    shown: &[u8],
    mode: FontMode,
    expected_reasons: [Option<&str>; 2],
) {
    let bytes = document(segments, shown, mode);
    check_case_bytes(name, &bytes, shown, expected_reasons);
}

fn check_case_bytes(name: &str, bytes: &[u8], shown: &[u8], expected_reasons: [Option<&str>; 2]) {
    let input = Fixture::new(name, bytes);
    let evidence = std::env::var_os(EVIDENCE_ENV).map(PathBuf::from);
    if let Some(dir) = &evidence {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{name}.pdf")), bytes).unwrap();
    }
    let native = PdfSceneEngine::new();
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let oracle = MupdfEngine::new(1);
    let (native_doc, _) = native.open(&input.0, None).unwrap();
    let (routed_doc, _) = routed.open(&input.0, None).unwrap();
    let (oracle_doc, _) = oracle.open(&input.0, None).unwrap();
    let expected_text = String::from_utf8(shown.to_vec()).unwrap();
    let mut failures = Vec::new();
    let mut rows = Vec::new();
    for scale in [1.0, 2.0] {
        let control = oracle
            .render(oracle_doc, request(1, scale))
            .unwrap()
            .unwrap();
        let malformed = oracle
            .render(oracle_doc, request(0, scale))
            .unwrap()
            .unwrap();
        let oracle_control = difference(&malformed, &control);
        eprintln!("{name} scale={scale} MuPDF malformed vs first-wins control: {oracle_control:?}");
        for (page, reference) in [(0, &malformed), (1, &control)] {
            let req = request(page, scale);
            assert_eq!(
                (reference.width, reference.height),
                (
                    (PAGE_SIZE.0 as f32 * scale) as u32,
                    (PAGE_SIZE.1 as f32 * scale) as u32
                )
            );
            let native_render = native.render(native_doc, req);
            let reason = native.fallback_reason(native_doc, page);
            let expected_reason = expected_reasons[page as usize];
            assert_eq!(reason, expected_reason, "{name}/page{page}/{scale}");
            assert_eq!(native_render.is_err(), expected_reason.is_some());
            let routed_render = routed.render(routed_doc, req).unwrap().unwrap();
            let routed_difference = difference(&routed_render, reference);
            if expected_reason.is_some() {
                assert_eq!(
                    routed_render.bgra, reference.bgra,
                    "fallback is byte-exact MuPDF"
                );
            }
            let native_difference;
            let native_error;
            match &native_render {
                Ok(Some(bitmap)) => {
                    native_difference = Some(difference(bitmap, reference));
                    native_error = None;
                }
                Err(error) => {
                    native_difference = None;
                    native_error = Some(error.as_str());
                }
                Ok(None) => panic!("{name}/page{page}/{scale}: native returned no bitmap"),
            }
            if let Some(delta) = &native_difference {
                if !delta.matches() {
                    failures.push(format!(
                        "{name}/page{page}/{scale}: native differs from MuPDF: {delta:?}"
                    ));
                }
            }
            if !routed_difference.matches() {
                failures.push(format!(
                    "{name}/page{page}/{scale}: routed differs from MuPDF: {routed_difference:?}"
                ));
            }
            let texts = [
                text(&native, native_doc, page),
                text(&routed, routed_doc, page),
                text(&oracle, oracle_doc, page),
            ];
            for (engine, actual) in ["native", "routed", "mupdf"].into_iter().zip(&texts) {
                if actual != &expected_text {
                    failures.push(format!(
                        "{name}/page{page}/{scale}: {engine} text {actual:?} != {expected_text:?}"
                    ));
                }
            }
            eprintln!(
                "{name} page={page} scale={scale} native={native_difference:?} native_error={native_error:?} routed={routed_difference:?} texts={texts:?}"
            );
            rows.push(format!("{{\"page\":{page},\"scale\":{scale},\"native\":{},\"native_error\":{},\"routed\":{},\"oracle_malformed_vs_first_wins\":{},\"texts\":[{},{},{}]}}",
                native_difference.as_ref().map(Difference::json).unwrap_or_else(|| "null".into()),
                native_error.map(quote).unwrap_or_else(|| "null".into()), routed_difference.json(), oracle_control.json(),
                quote(&texts[0]), quote(&texts[1]), quote(&texts[2])));
            if let Some(dir) = &evidence {
                let prefix = format!("{name}-p{page}-scale{}", scale as u32);
                save_png(&dir.join(format!("{prefix}-mupdf.png")), reference);
                save_png(&dir.join(format!("{prefix}-routed.png")), &routed_render);
                if let Ok(Some(bitmap)) = &native_render {
                    save_png(&dir.join(format!("{prefix}-native.png")), bitmap);
                }
            }
        }
    }
    native.close(native_doc);
    routed.close(routed_doc);
    oracle.close(oracle_doc);
    if expected_reasons[0] == Some(AMBIGUOUS) {
        exact_first_request_and_later_tiles(&input);
    }
    if let Some(dir) = &evidence {
        let result = format!(
            "{{\n\"case\":{},\n\"contract\":\"engine must match independent MuPDF or explicitly reject native with diagnosed fallback; stable reference interiors/background eroded 2px use max delta 5; global mean <=2/255; fallback requests byte-exact\",\n\"first_byte_shared_and_later_tiles_exact\":{},\n\"rows\":[{}],\n\"failures\":[{}]\n}}\n",
            quote(name),
            expected_reasons[0] == Some(AMBIGUOUS),
            rows.join(",\n"),
            failures
                .iter()
                .map(|error| quote(error))
                .collect::<Vec<_>>()
                .join(",\n")
        );
        std::fs::write(dir.join(format!("{name}.json")), result).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn ordered_embedded_format4_font_matches_mupdf() {
    let control = format4_font::first_wins_control(DUPLICATE);
    check_case(
        "ordered-control",
        &control,
        b"ABC",
        FontMode::Unicode,
        [None, None],
    );
}
#[test]
fn duplicated_embedded_format4_segments_match_mupdf() {
    check_case(
        "duplicate-exact-hepr",
        DUPLICATE,
        b"ABC",
        FontMode::Unicode,
        [Some(AMBIGUOUS), None],
    );
}
#[test]
fn unsorted_overlapping_embedded_format4_segments_match_mupdf() {
    check_case(
        "unsorted-overlap-exact-hepr",
        UNSORTED_OVERLAP,
        b"0@ABCD",
        FontMode::Unicode,
        [Some(AMBIGUOUS), None],
    );
}
#[test]
fn overlapping_indexed_format4_segments_match_mupdf() {
    check_case(
        "overlap-indexed",
        &[(65, 66, 1), (66, 67, 3)],
        b"ABC",
        FontMode::Indexed,
        [Some(AMBIGUOUS), None],
    );
}
#[test]
fn glyph_zero_first_owner_is_not_silently_replaced() {
    check_case(
        "zero-shadow",
        &[(65, 65, 1), (66, 66, 0), (66, 66, 3), (67, 67, 4)],
        b"ABC",
        FontMode::Indexed,
        [Some(AMBIGUOUS), Some("missing glyph outline")],
    );
}
#[test]
fn symbolic_format4_uses_the_same_explicit_page_fallback() {
    check_case(
        "symbol-duplicate",
        DUPLICATE,
        b"ABC",
        FontMode::Symbol,
        [Some(AMBIGUOUS), None],
    );
}
#[test]
fn unselected_bad_record_does_not_force_a_valid_page_to_fallback() {
    check_case(
        "unused-bad-record",
        DUPLICATE,
        b"ABC",
        FontMode::UnusedBadRecord,
        [None, None],
    );
}
#[test]
fn embedded_cid_direct_gids_do_not_consult_the_bad_cmap() {
    check_case(
        "cid-direct-gids",
        DUPLICATE,
        b"ABC",
        FontMode::Cid,
        [None, None],
    );
}
#[test]
fn an_ambiguous_dmap_delta_reaches_the_same_page_fallback() {
    // The cmap alone is well ordered; only the DMAP delta read-fonts consults
    // first is malformed.
    check_case(
        "dmap-delta",
        DUPLICATE,
        b"ABC",
        FontMode::DmapDelta,
        [Some(AMBIGUOUS), None],
    );
}
#[test]
fn an_ordered_dmap_delta_keeps_the_page_native() {
    check_case(
        "dmap-ordered",
        DUPLICATE,
        b"ABC",
        FontMode::DmapOrdered,
        [None, None],
    );
}
#[test]
fn clipping_only_text_still_falls_back_instead_of_caching_a_wrong_clip() {
    let bytes = format4_font::document_clip(DUPLICATE, b"ABC", FontMode::Unicode);
    check_case_bytes("clip-only-text", &bytes, b"ABC", [Some(AMBIGUOUS), None]);
}
