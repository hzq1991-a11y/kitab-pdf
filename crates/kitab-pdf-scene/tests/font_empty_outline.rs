//! D93: searchable ClearScan text need not imply visible glyph geometry.
//! Fixtures contain only generated CID CFF1 bytes and need no system fonts.
use hayro::hayro_interpret::font::{Glyph, GlyphRun, OutlineError};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
    InterpreterSettings,
};
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::BezPath;

#[path = "support/empty_cff.rs"]
mod empty_cff;

#[derive(Debug, PartialEq)]
enum Status {
    Hidden,
    Empty,
    Ink,
    Unavailable,
    Decode,
}
#[derive(Debug)]
struct Observed {
    gid: u32,
    unicode: Option<BfString>,
    status: Status,
    clips: bool,
}
#[derive(Default)]
struct Capture(Vec<Observed>);
impl<'a> Device<'a> for Capture {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _: hayro::hayro_interpret::BlendMode,
    ) {
    }
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {
        if !run.is_text_extraction_pass() {
            return;
        }
        for glyph in run.glyphs() {
            let Glyph::Outline(outline) = &**glyph else {
                panic!("expected embedded CFF outline glyph")
            };
            let status = match outline.try_outline() {
                Ok(None) => Status::Hidden,
                Ok(Some(path)) if path.elements().is_empty() => Status::Empty,
                Ok(Some(_)) => Status::Ink,
                Err(OutlineError::Unavailable) => Status::Unavailable,
                Err(OutlineError::Decode(_)) => Status::Decode,
            };
            // The compatibility wrapper must never return partial geometry after a decode error.
            if status == Status::Decode {
                assert!(
                    outline.outline().elements().is_empty(),
                    "legacy wrapper delivered a partial invalid outline"
                );
            }
            self.0.push(Observed {
                gid: outline.glyph_id().to_u32(),
                unicode: outline.as_unicode(),
                status,
                clips: run.clips_text(),
            });
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
fn capture(pdf: &Pdf) -> Vec<Observed> {
    let page = &pdf.pages()[0];
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        page.intersected_crop_box().to_kurbo(),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut out = Capture::default();
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut out);
    out.0
}
fn diagnostics(pdf: &Pdf) -> kitab_pdf_scene::diagnostics::SceneDiagnostics {
    let (_, skipped, info) = compile_page_at(pdf, 0, 1.0).expect("fixture compiles");
    assert_eq!(
        skipped, 0,
        "fixture must exercise font diagnostics rather than an unrelated fallback"
    );
    info.diagnostics
}

#[test]
fn visible_unicode_string_with_valid_empty_cff_is_not_missing_ink() {
    let pdf = empty_cff::document(1, 0, false);
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].gid, 1);
    assert_eq!(glyphs[0].unicode, Some(BfString::String("00".into())));
    assert_eq!(glyphs[0].status, Status::Empty);
    let d = diagnostics(&pdf);
    assert_eq!(
        d.empty_visible_outlines, 1,
        "legal empty remains observable"
    );
    assert_eq!(d.failed_outlines, 0);
    assert_eq!(d.missing_glyphs, 0);
    assert_eq!(d.fallback_reason(), None);
}

#[test]
fn ordinary_embedded_cff_outline_still_has_ink() {
    let pdf = empty_cff::document(2, 0, false);
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].gid, 2);
    assert_eq!(glyphs[0].status, Status::Ink);
    let d = diagnostics(&pdf);
    assert_eq!(d.empty_visible_outlines, 0);
    assert_eq!(d.failed_outlines, 0);
    assert_eq!(d.fallback_reason(), None);
}

#[test]
fn corrupt_charstring_is_an_error_and_does_not_publish_its_partial_path() {
    let pdf = empty_cff::document(3, 0, false);
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].gid, 3);
    assert_eq!(glyphs[0].status, Status::Decode);
    let d = diagnostics(&pdf);
    assert_eq!(d.failed_outlines, 1);
    assert!(d.fallback_reason().is_some());
}

#[test]
fn out_of_range_gid_remains_unavailable_and_requires_fallback() {
    let pdf = empty_cff::document(1, 0, true);
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(
        glyphs[0].gid, 400,
        "inverse CID mapping selects an out-of-range GID"
    );
    assert_eq!(glyphs[0].status, Status::Unavailable);
    let d = diagnostics(&pdf);
    assert_eq!(d.failed_outlines, 1);
    assert!(d.fallback_reason().is_some());
}

#[test]
fn notdef_is_not_excused_by_a_successfully_empty_program() {
    let pdf = empty_cff::document(0, 0, false);
    let glyphs = capture(&pdf);
    assert_eq!(glyphs[0].gid, 0);
    assert_eq!(glyphs[0].status, Status::Empty);
    let d = diagnostics(&pdf);
    assert_eq!(d.missing_glyphs, 1);
    assert!(d.fallback_reason().is_some());
}

#[test]
fn clipping_only_text_accepts_legal_empty_but_rejects_corrupt_outline() {
    for (code, expected) in [(1, Status::Empty), (2, Status::Ink), (3, Status::Decode)] {
        let pdf = empty_cff::document(code, 7, false);
        let glyphs = capture(&pdf);
        assert_eq!(glyphs.len(), 1);
        assert!(glyphs[0].clips);
        assert_eq!(glyphs[0].status, expected);
        let d = diagnostics(&pdf);
        assert_eq!(d.failed_outlines, usize::from(code == 3));
        assert_eq!(
            d.fallback_reason().is_some(),
            code == 3,
            "Tr7 must validate the shape that clips subsequent drawing"
        );
    }
}

#[test]
fn hidden_ocr_text_does_not_require_visible_outlines() {
    for code in [1, 3] {
        let pdf = empty_cff::document(code, 3, false);
        let glyphs = capture(&pdf);
        assert_eq!(glyphs.len(), 1);
        assert!(!glyphs[0].clips);
        let d = diagnostics(&pdf);
        assert_eq!(d.failed_outlines, 0);
        assert_eq!(d.empty_visible_outlines, 0);
        assert_eq!(d.fallback_reason(), None);
    }
}
