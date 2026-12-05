//! Self-contained probes for hayro CID decoding and Unicode fallback boundaries.
//! These regressions intentionally expose behavior below the system-font resolver.

use hayro::hayro_interpret::font::{FontData, FontQuery};
use hayro::hayro_interpret::font::{Glyph, GlyphRun, StandardFont};
use hayro::hayro_interpret::hayro_cmap::{BfString, CMap, CMapName};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
    InterpreterSettings,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{BezPath, Point};
use std::sync::{Arc, Mutex};

#[path = "support/cmap_font.rs"]
mod cmap_font;

fn stream(text: &str) -> Vec<u8> {
    format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()).into_bytes()
}

fn document(encoding: &str, mappings: Option<&str>, shown: &str) -> Pdf {
    document_with_metrics(encoding, mappings, shown, "/DW 1000 /W [10 [500 900]]")
}

fn document_with_metrics(
    encoding: &str,
    mappings: Option<&str>,
    shown: &str,
    metrics: &str,
) -> Pdf {
    let to_unicode = mappings
        .map(|mappings| {
            stream(&format!(
                "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         /CMapName /EdgeUnicode def /CMapType 2 def\n\
         2 begincodespacerange <01> <7F> <0000> <FFFF> endcodespacerange\n\
         {} beginbfchar {mappings} endbfchar\n\
         endcmap CMapName currentdict /CMap defineresource pop end end",
                mappings.matches('<').count() / 2,
            ))
        })
        .unwrap_or_else(|| b"null".to_vec());
    let unicode_ref = if mappings.is_some() {
        "/ToUnicode 8 0 R"
    } else {
        ""
    };
    let encoding = if encoding.starts_with('/') && !encoding.contains(char::is_whitespace) {
        encoding.as_bytes().to_vec()
    } else {
        CMap::parse(encoding.as_bytes(), |_| None)
            .expect("custom encoding must parse before testing glyph selection");
        stream(encoding)
    };
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 220] \
          /Resources << /Font << /F1 4 0 R >> >> /Contents 9 0 R >>"
            .to_vec(),
        format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /UninstalledEdgeFont \
             /Encoding 7 0 R /DescendantFonts [5 0 R] {unicode_ref} >>"
        )
        .into_bytes(),
        format!(
            "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /UninstalledEdgeFont \
          /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
          /FontDescriptor 6 0 R {metrics} >>"
        )
        .into_bytes(),
        b"<< /Type /FontDescriptor /FontName /UninstalledEdgeFont /Flags 4 \
          /FontBBox [0 -200 1000 1000] /ItalicAngle 0 /Ascent 880 /Descent -120 \
          /CapHeight 880 /StemV 80 >>"
            .to_vec(),
        encoding,
        to_unicode,
        stream(&format!("BT /F1 36 Tf 40 130 Td <{shown}> Tj ET")),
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
            offsets.len(),
        )
        .as_bytes(),
    );
    Pdf::new(bytes).expect("valid self-contained CID edge fixture")
}

#[derive(Debug)]
struct CapturedGlyph {
    code: u32,
    glyph_id: u32,
    text: Option<BfString>,
    x: f64,
    y: f64,
    byte_len: Option<usize>,
    advance: Option<f32>,
    font_key: u128,
    stretch: f64,
    outline_segments: usize,
}

#[derive(Default)]
struct Capture(Vec<CapturedGlyph>);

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
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        if !run.is_text_extraction_pass() {
            return;
        }
        for glyph in run.glyphs() {
            let Glyph::Outline(outline) = &**glyph else {
                panic!("expected outline glyph");
            };
            let origin = (props.transform * glyph.transform()) * Point::ORIGIN;
            self.0.push(CapturedGlyph {
                code: glyph.char_code(),
                glyph_id: outline.glyph_id().to_u32(),
                text: glyph.as_unicode(),
                x: origin.x,
                y: origin.y,
                byte_len: outline.char_code_len(),
                advance: outline.advance_width(),
                font_key: outline.identifier().cache_key(),
                stretch: outline.pdf_stretch(),
                outline_segments: outline.outline().elements().len(),
            });
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn capture(pdf: &Pdf) -> Vec<CapturedGlyph> {
    capture_with_settings(
        pdf,
        InterpreterSettings {
            // Deterministic substitute; no platform fonts or external test files.
            font_resolver: Arc::new(|_| Some(StandardFont::Helvetica.get_font_data())),
            ..InterpreterSettings::default()
        },
    )
}

fn capture_with_settings(pdf: &Pdf, settings: InterpreterSettings) -> Vec<CapturedGlyph> {
    let page = &pdf.pages()[0];
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        page.intersected_crop_box().to_kurbo(),
        &cache,
        page.xref(),
        settings,
    );
    let mut capture = Capture::default();
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut capture);
    capture.0
}

const TWO_BYTE_ENCODING: &str = "\
/CIDInit /ProcSet findresource begin 12 dict begin begincmap
/CMapName /EdgeTwoByte def /CMapType 1 def
1 begincodespacerange <0000> <FFFF> endcodespacerange
2 begincidchar <0001> 10 <0002> 11 endcidchar
endcmap CMapName currentdict /CMap defineresource pop end end";

#[test]
fn a_valid_unmapped_code_keeps_its_two_byte_boundary() {
    let glyphs = capture(&document(
        TWO_BYTE_ENCODING,
        Some("<0001> <0041> <0002> <0042>"),
        "FFFE0002",
    ));
    assert_eq!(
        glyphs.len(),
        2,
        "unmapped FFFE is one code, not two bytes: {glyphs:?}"
    );
    assert_eq!(glyphs[0].code, 0xFFFE);
    assert_eq!(glyphs[0].glyph_id, 0);
    assert_eq!(glyphs[1].code, 2);
    assert_ne!(glyphs[1].glyph_id, 0);
    assert_eq!(glyphs[1].text, Some(BfString::Char('B')));
    assert!((glyphs[1].x - glyphs[0].x - 36.0).abs() < 0.01);
}

const MIXED_ENCODING: &str = "\
/CIDInit /ProcSet findresource begin 12 dict begin begincmap
/CMapName /EdgeMixedLength def /CMapType 1 def
2 begincodespacerange <01> <7F> <0000> <00FF> endcodespacerange
2 begincidchar <01> 10 <0001> 11 endcidchar
endcmap CMapName currentdict /CMap defineresource pop end end";

#[test]
fn equal_numeric_codes_use_their_own_cid_unicode_and_metrics() {
    let glyphs = capture(&document(
        MIXED_ENCODING,
        Some("<01> <0041> <0001> <0042>"),
        "0001010001",
    ));
    assert_eq!(glyphs.len(), 3);
    assert_eq!(glyphs.iter().map(|g| g.code).collect::<Vec<_>>(), [1, 1, 1]);
    assert_eq!(
        glyphs.iter().map(|g| g.byte_len).collect::<Vec<_>>(),
        [Some(2), Some(1), Some(2)]
    );
    assert_eq!(glyphs[0].text, Some(BfString::Char('B')));
    assert_eq!(glyphs[1].text, Some(BfString::Char('A')));
    assert_ne!(glyphs[0].glyph_id, 0);
    assert_ne!(glyphs[1].glyph_id, 0);
    assert_ne!(glyphs[0].glyph_id, glyphs[1].glyph_id);
    assert_eq!(glyphs[0].glyph_id, glyphs[2].glyph_id);
    assert_eq!(glyphs[0].advance, Some(900.0));
    assert_eq!(glyphs[1].advance, Some(500.0));
    assert!((glyphs[1].x - glyphs[0].x - 32.4).abs() < 0.01);
    assert!((glyphs[2].x - glyphs[1].x - 18.0).abs() < 0.01);
}

#[test]
fn equal_cids_from_different_lengths_keep_distinct_unicode() {
    let encoding = MIXED_ENCODING.replace("<0001> 11", "<0001> 10");
    let pdf = document(&encoding, Some("<01> <0041> <0001> <0042>"), "000101");
    let glyphs = capture(&pdf);
    assert_ne!(glyphs[0].glyph_id, 0);
    assert_ne!(glyphs[1].glyph_id, 0);
    assert_ne!(glyphs[0].glyph_id, glyphs[1].glyph_id);
    assert_eq!(glyphs[0].text, Some(BfString::Char('B')));
    assert_eq!(glyphs[1].text, Some(BfString::Char('A')));
    assert_eq!(glyphs[0].advance, Some(500.0));
    assert_eq!(glyphs[1].advance, Some(500.0));
    let (_, _, info) = kitab_pdf_scene::device::compile_page_at(&pdf, 0, 1.0).unwrap();
    assert_eq!(info.diagnostics.missing_glyphs, 0);
}

#[test]
fn mixed_lengths_select_vertical_cid_widths_and_origins() {
    let encoding = MIXED_ENCODING.replace("/CMapType 1 def", "/CMapType 1 def /WMode 1 def");
    let pdf = document_with_metrics(
        &encoding,
        Some("<01> <0041> <0001> <0042>"),
        "0001010001",
        "/DW 1000 /W [10 [500 900]] /W2 [10 [-600 100 700 -1200 300 900]]",
    );
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 3);
    // Origin difference includes 1200 vertical advance and the differing v1/v2.
    assert!((glyphs[1].x - glyphs[0].x - 7.2).abs() < 0.01);
    assert!((glyphs[1].y - glyphs[0].y - 36.0).abs() < 0.01);
    assert!((glyphs[2].x - glyphs[1].x + 7.2).abs() < 0.01);
    assert!((glyphs[2].y - glyphs[1].y - 28.8).abs() < 0.01);
}

#[test]
fn variable_width_codespaces_do_not_report_reachable_lengths_as_ambiguous() {
    // UniGB-UTF16 style: a two-byte range plus a four-byte range. Reading
    // 00 00 4E 2D stops at the two-byte code 0000, so 4E2D must not be
    // mistaken for a value with two live lengths.
    let encoding = "\
/CIDInit /ProcSet findresource begin 12 dict begin begincmap
/CMapName /EdgeUtf16Like def /CMapType 1 def
2 begincodespacerange <0000> <FFFF> <00000000> <0010FFFF> endcodespacerange
1 begincidchar <4E2D> 10 endcidchar
endcmap CMapName currentdict /CMap defineresource pop end end";
    let glyphs = capture(&document(encoding, Some("<4E2D> <0041>"), "4E2D"));
    assert_eq!(glyphs.len(), 1);
    assert_ne!(glyphs[0].glyph_id, 0);
    assert_eq!(glyphs[0].text, Some(BfString::Char('A')));
}

#[test]
fn a_variation_selector_sequence_can_use_its_base_fallback_glyph() {
    let base = capture(&document("/Identity-H", Some("<0001> <0041>"), "0001"));
    for (mapping, expected) in [
        ("<0001> <0041FE00>", "A\u{FE00}"),
        ("<0001> <0041DB40DD00>", "A\u{E0100}"),
    ] {
        let variant = capture(&document("/Identity-H", Some(mapping), "0001"));
        assert_eq!(variant.len(), 1);
        assert_eq!(variant[0].text, Some(BfString::String(expected.into())));
        assert_ne!(base[0].glyph_id, 0);
        assert_eq!(
            variant[0].glyph_id, base[0].glyph_id,
            "unsupported selectors should use the base glyph, preserving logical text"
        );
    }
}

#[test]
fn a_multicharacter_mapping_is_not_replaced_with_its_first_character() {
    let base = capture(&document("/Identity-H", Some("<0001> <0066>"), "0001"));
    let sequence = capture(&document("/Identity-H", Some("<0001> <00660069>"), "0001"));
    assert_ne!(base[0].glyph_id, 0, "the substitute has a nominal f glyph");
    assert_eq!(sequence[0].text, Some(BfString::String("fi".into())));
    assert_eq!(
        sequence[0].glyph_id, 0,
        "a sequence must not select a random substitute GID"
    );
}

#[test]
fn an_unmapped_substitute_cid_is_not_used_as_a_glyph_id() {
    let pdf = document("/Identity-H", None, "002A");
    let glyphs = capture(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].code, 42);
    assert_eq!(glyphs[0].glyph_id, 0);
    assert_eq!(glyphs[0].text, None);
    let (_, _, info) = kitab_pdf_scene::device::compile_page_at(&pdf, 0, 1.0).unwrap();
    assert_eq!(info.diagnostics.missing_glyphs, 1);
    assert_eq!(
        info.diagnostics.fallback_reason(),
        Some("missing glyph outline")
    );
}

#[test]
fn mapped_two_byte_codes_are_a_positive_control() {
    let glyphs = capture(&document(
        TWO_BYTE_ENCODING,
        Some("<0001> <0041> <0002> <0042>"),
        "00010002",
    ));
    assert_eq!(
        glyphs.iter().map(|glyph| glyph.code).collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(glyphs.iter().all(|glyph| glyph.glyph_id != 0));
    assert_eq!(glyphs[0].text, Some(BfString::Char('A')));
    assert_eq!(glyphs[1].text, Some(BfString::Char('B')));
    assert!((glyphs[1].x - glyphs[0].x - 18.0).abs() < 0.01);
}

#[test]
fn codespace_reading_uses_byte_rectangles_and_checks_offsets() {
    let cmap = CMap::parse(
        b"1 begincodespacerange <8140> <9FFC> endcodespacerange",
        |_| None,
    )
    .unwrap();
    assert_eq!(cmap.read_code(&[0x86, 0xA9], 0), Some((0x86A9, 2)));
    // 8210 is numerically between the endpoints, but its low byte is outside 40..FC.
    assert_eq!(cmap.read_code(&[0x82, 0x10], 0), None);
    assert_eq!(cmap.read_code(&[0x00, 0x86, 0xA9], 1), Some((0x86A9, 2)));
    assert_eq!(cmap.read_code(&[0x86], 0), None);
    assert_eq!(cmap.read_code(&[], 0), None);
    assert_eq!(cmap.read_code(&[0x86, 0xA9], usize::MAX), None);
}

#[test]
fn codespace_reading_inherits_base_and_supports_identity() {
    const BASE: &[u8] = b"1 begincodespacerange <8140> <9FFC> endcodespacerange";
    let cmap = CMap::parse(
        b"/EdgeBase usecmap 1 begincodespacerange <20> <7F> endcodespacerange",
        |name| match name {
            CMapName::Custom(b"EdgeBase") => Some(BASE),
            _ => None,
        },
    )
    .unwrap();
    assert_eq!(cmap.read_code(&[0x86, 0xA9], 0), Some((0x86A9, 2)));
    assert_eq!(cmap.read_code(b"A", 0), Some((0x41, 1)));
    for cmap in [CMap::identity_h(), CMap::identity_v()] {
        assert_eq!(cmap.read_code(&[0, 1], 0), Some((1, 2)));
        assert_eq!(cmap.read_code(&[0], 0), None);
    }
}

#[test]
fn missing_codespace_declarations_keep_legacy_mapping_recovery() {
    let encoding =
        TWO_BYTE_ENCODING.replace("1 begincodespacerange <0000> <FFFF> endcodespacerange", "");
    let cmap = CMap::parse(encoding.as_bytes(), |_| None).unwrap();
    assert_eq!(cmap.read_code(&[0, 1], 0), None);
    let glyphs = capture(&document(
        &encoding,
        Some("<0001> <0041> <0002> <0042>"),
        "00010002",
    ));
    assert_eq!(
        glyphs.iter().map(|glyph| glyph.code).collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(glyphs.iter().all(|glyph| glyph.glyph_id != 0));
    assert_eq!(glyphs[0].text, Some(BfString::Char('A')));
    assert_eq!(glyphs[1].text, Some(BfString::Char('B')));
}

#[test]
fn all_four_source_lengths_survive_actual_pdf_decoding() {
    let encoding = "begincmap /CMapType 1 def /CMapName /FourLengths def
        4 begincodespacerange <01> <7F> <0001> <007F> <000001> <00007F> <00000001> <0000007F> endcodespacerange
        4 begincidchar <01> 10 <0001> 11 <000001> 12 <00000001> 13 endcidchar endcmap";
    let glyphs = capture(&document(
        encoding,
        Some("<01> <0041> <0001> <0042> <000001> <0043> <00000001> <0044>"),
        "01000100000100000001",
    ));
    assert_eq!(glyphs.len(), 4);
    for (index, expected) in ['A', 'B', 'C', 'D'].into_iter().enumerate() {
        assert_eq!(glyphs[index].code, 1);
        assert_eq!(glyphs[index].byte_len, Some(index + 1));
        assert_eq!(glyphs[index].text, Some(BfString::Char(expected)));
        assert_ne!(glyphs[index].glyph_id, 0);
    }
    assert_eq!(glyphs[0].advance, Some(500.0));
    assert_eq!(glyphs[1].advance, Some(900.0));
    assert_eq!(glyphs[2].advance, Some(1000.0));
    assert_eq!(glyphs[3].advance, Some(1000.0));
}

#[test]
fn a_missing_character_resolves_another_program_and_preserves_pdf_metrics() {
    let primary: FontData = Arc::new(cmap_font::font('A', 600));
    let secondary: FontData = Arc::new(cmap_font::font('B', 1200));
    for data in [&primary, &secondary] {
        ttf_parser::Face::parse(data.as_ref().as_ref(), 0).expect("generated substitute SFNT");
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let settings = InterpreterSettings {
        font_resolver: Arc::new(move |query| {
            let required = match query {
                FontQuery::Fallback(query) => query.required_unicode,
                FontQuery::Standard(_) => None,
            };
            seen.lock().unwrap().push(required);
            match required {
                None => Some((primary.clone(), 0)),
                Some('B') => Some((secondary.clone(), 0)),
                _ => None,
            }
        }),
        ..InterpreterSettings::default()
    };
    let pdf = document(
        TWO_BYTE_ENCODING,
        Some("<0001> <0041> <0002> <0042>"),
        "0001000200020001",
    );
    let glyphs = capture_with_settings(&pdf, settings);
    assert_eq!(glyphs.len(), 4);
    assert!(
        glyphs
            .iter()
            .all(|glyph| glyph.glyph_id == 1 && glyph.outline_segments > 0)
    );
    assert_ne!(
        glyphs[0].font_key, glyphs[1].font_key,
        "GID 1 belongs to two different programs"
    );
    assert_eq!(glyphs[1].font_key, glyphs[2].font_key);
    assert_eq!(glyphs[1].text, Some(BfString::Char('B')));
    assert_eq!(glyphs[1].advance, Some(900.0));
    assert!((glyphs[0].stretch - 500.0 / 600.0).abs() < 1e-6);
    assert!((glyphs[1].stretch - 900.0 / 1200.0).abs() < 1e-6);
    assert!((glyphs[1].x - glyphs[0].x - 18.0).abs() < 0.01);
    assert!((glyphs[2].x - glyphs[1].x - 32.4).abs() < 0.01);
    assert_eq!(
        *requests.lock().unwrap(),
        [None, Some('B')],
        "repeat character uses the per-font cache"
    );
}

#[test]
fn unsuccessful_character_fallback_is_cached_and_keeps_logical_text() {
    let primary: FontData = Arc::new(cmap_font::font('A', 600));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let settings = InterpreterSettings {
        font_resolver: Arc::new(move |query| {
            let required = match query {
                FontQuery::Fallback(query) => query.required_unicode,
                FontQuery::Standard(_) => None,
            };
            seen.lock().unwrap().push(required);
            // Deliberately violate the request: the font layer must verify GID itself.
            Some((primary.clone(), 0))
        }),
        ..InterpreterSettings::default()
    };
    let glyphs = capture_with_settings(
        &document(TWO_BYTE_ENCODING, Some("<0002> <0042>"), "00020002"),
        settings,
    );
    assert_eq!(glyphs.len(), 2);
    assert!(glyphs.iter().all(|glyph| glyph.glyph_id == 0));
    assert!(
        glyphs
            .iter()
            .all(|glyph| glyph.text == Some(BfString::Char('B')))
    );
    assert_eq!(*requests.lock().unwrap(), [None, Some('B')]);
}
