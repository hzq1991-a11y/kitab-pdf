//! Self-contained extraction regressions; no optional external fixture files.
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{Affine, Rect};
use kitab_pdf_scene::text::{GlyphChar, extract_text};

fn stream(data: &str) -> Vec<u8> {
    format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len()).into_bytes()
}

fn document(contents: &[String], font: &str, extra: &[Vec<u8>]) -> Pdf {
    let first_page = 4 + extra.len();
    let kids = (0..contents.len())
        .map(|index| format!("{} 0 R", first_page + index * 2))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!(
            "<< /Type /Pages /Count {} /Kids [{kids}] >>",
            contents.len()
        )
        .into_bytes(),
        font.as_bytes().to_vec(),
    ];
    objects.extend_from_slice(extra);
    for (index, content) in contents.iter().enumerate() {
        let page = first_page + index * 2;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 220] \
             /Resources << /Font << /F1 3 0 R >> \
             /Properties << /Alt << /ActualText <FEFF4E2DD83DDE00> >> >> >> \
             /Contents {} 0 R >>",
                page + 1,
            )
            .into_bytes(),
        );
        objects.push(stream(content));
    }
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
    Pdf::new(bytes).expect("valid self-contained text fixture")
}

const HELVETICA: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

#[test]
fn reading_order_uses_advances_and_baselines() {
    let pdf = document(
        &["BT /F1 12 Tf 20 130 Td [(me)20(rge,)-240(now.)] TJ 0 -15 Td (A B.) Tj ET".into()],
        HELVETICA,
        &[],
    );
    let result = kitab_pdf_scene::text::reading_chars(&pdf, 0).unwrap();
    let lines: Vec<_> = result.chunk_by(|a, b| a.line == b.line).map(text).collect();
    assert_eq!(lines, ["merge, now.", "A B."]);
}

#[test]
fn real_document_reading_order() {
    for (name, expected) in [
        ("cpdfmanual.pdf", "cpdf -merge in.pdf in2.pdf"),
        ("lshort-zh-cn.pdf", "参与此次修订的朋友包括："),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join(name);
        if !path.is_file() {
            continue;
        }
        let pdf = Pdf::new(std::fs::read(path).unwrap()).unwrap();
        let chars = kitab_pdf_scene::text::reading_chars(&pdf, 2).unwrap();
        let s = chars
            .chunk_by(|a, b| a.line == b.line)
            .map(text)
            .collect::<Vec<_>>()
            .join("\n");
        eprintln!("{name}\n{}", s.chars().take(850).collect::<String>());
        assert!(s.contains(expected), "{name} missing {expected}");
    }
}

fn chars(pdf: &Pdf, page: usize) -> Vec<GlyphChar> {
    extract_text(pdf, page).expect("extract text")
}

fn text(chars: &[GlyphChar]) -> String {
    chars.iter().map(|ch| ch.ch).collect()
}

fn bounds(ch: &GlyphChar) -> Rect {
    Rect::new(
        ch.x.into(),
        ch.y.into(),
        (ch.x + ch.w).into(),
        (ch.y + ch.h).into(),
    )
}

#[test]
fn every_text_rendering_mode_is_extracted_once() {
    let pages = (0..8)
        .map(|mode| format!("BT /F1 40 Tf {mode} Tr 50 100 Td (AB) Tj ET"))
        .collect::<Vec<_>>();
    let pdf = document(&pages, HELVETICA, &[]);
    for mode in 0..8 {
        assert_eq!(text(&chars(&pdf, mode)), "AB", "text render mode {mode}");
    }
}

#[test]
fn distinct_identical_overprints_are_not_deduplicated() {
    // The interpreter reuses its scratch glyph buffer. Equal coordinates, glyph
    // identities or scratch addresses must not merge these separate Tj events.
    let pages = vec![
        "BT /F1 40 Tf 0 Tr 1 0 0 1 50 100 Tm (AB) Tj 1 Tr 1 0 0 1 50 100 Tm (AB) Tj ET".into(),
        "BT /F1 40 Tf 2 Tr 1 0 0 1 50 100 Tm (AB) Tj 1 0 0 1 50 100 Tm (AB) Tj ET".into(),
        "BT /F1 40 Tf 0 Tr 1 0 0 1 50 100 Tm (AB) Tj 1 0 0 1 50 100 Tm (AB) Tj ET".into(),
    ];
    let pdf = document(&pages, HELVETICA, &[]);
    for page in 0..pages.len() {
        assert_eq!(text(&chars(&pdf, page)), "ABAB", "overprint fixture {page}");
    }
}

fn cmap(mappings: &str, count: usize) -> Vec<u8> {
    stream(&format!(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def \
         /CMapName /TextRegression def /CMapType 2 def \
         1 begincodespacerange <00> <FF> endcodespacerange \
         {count} beginbfchar {mappings} endbfchar \
         endcmap CMapName currentdict /CMap defineresource pop end end"
    ))
}

#[test]
fn complete_unicode_sequences_share_the_glyph_box() {
    let pdf = document(
        &["BT /F1 40 Tf 50 100 Td (ABC ) Tj ET".into()],
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 4 0 R >>",
        &[cmap(
            "<41> <00660069> <42> <00650301> <43> <D83DDE00> <20> <200D>",
            4,
        )],
    );
    let extracted = chars(&pdf, 0);
    assert_eq!(text(&extracted), "fie\u{301}\u{1f600}\u{200d}");
    assert_eq!(
        bounds(&extracted[0]),
        bounds(&extracted[1]),
        "fi shares one glyph geometry"
    );
    assert_eq!(
        bounds(&extracted[2]),
        bounds(&extracted[3]),
        "combining sequence shares its glyph geometry"
    );
    assert_eq!(
        extracted[5].w, 0.0,
        "empty-outline logical character is retained at zero width"
    );
    assert!(extracted.iter().all(|ch| bounds(ch).is_finite()));
    let mut sorted = extracted.clone();
    sorted.sort_by(|a, b| a.line.cmp(&b.line).then(a.x.total_cmp(&b.x)));
    assert_eq!(
        text(&sorted),
        "fie\u{301}\u{1f600}\u{200d}",
        "stable geometric ordering preserves cluster codepoints"
    );
}

#[test]
fn actual_text_replaces_the_enclosed_glyphs_at_their_shared_extent() {
    let pdf = document(
        &[
            "/Span << /ActualText (replacement) >> BDC BT /F1 40 Tf 50 100 Td (AB) Tj ET EMC"
                .into(),
            "BT /F1 40 Tf 50 100 Td (AB) Tj ET".into(),
        ],
        HELVETICA,
        &[],
    );
    let replaced = chars(&pdf, 0);
    let original = chars(&pdf, 1);
    let expected = bounds(&original[0]).union(bounds(&original[1]));
    assert_eq!(text(&replaced), "replacement");
    for ch in &replaced {
        let rect = bounds(ch);
        assert!((rect.x0 - expected.x0).abs() < 0.001);
        assert!((rect.y0 - expected.y0).abs() < 0.001);
        assert!((rect.x1 - expected.x1).abs() < 0.001);
        assert!((rect.y1 - expected.y1).abs() < 0.001);
    }
}

#[test]
fn nested_empty_and_named_actual_text_scopes_are_respected() {
    let pdf = document(&[
        "/Span << /ActualText (outer) >> BDC BT /F1 40 Tf 50 100 Td (A) Tj ET /Span << /ActualText (inner) >> BDC BT /F1 40 Tf 80 100 Td (B) Tj ET EMC EMC".into(),
        "BT /F1 40 Tf 20 100 Td (A) Tj ET /Span << /ActualText () >> BDC BT /F1 40 Tf 60 100 Td (B) Tj ET EMC BT /F1 40 Tf 100 100 Td (C) Tj ET".into(),
        "/P BMC /Span /Alt BDC BT /F1 40 Tf 50 100 Td (AB) Tj ET EMC EMC".into(),
        "/Span << /ActualText (unfinished) >> BDC BT /F1 40 Tf 50 100 Td (AB) Tj ET".into(),
    ], HELVETICA, &[]);
    for (page, expected) in ["outer", "AC", "\u{4e2d}\u{1f600}", "unfinished"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            text(&chars(&pdf, page)),
            expected,
            "ActualText scope fixture {page}"
        );
    }
}

#[test]
fn actual_text_supports_pdfdocencoding_utf8_and_vector_content() {
    let pdf = document(
        &[
            "/Span << /ActualText <93A0> >> BDC BT /F1 40 Tf 50 100 Td (AB) Tj ET EMC".into(),
            "/Span << /ActualText <EFBBBF66C3A9> >> BDC BT /F1 40 Tf 50 100 Td (AB) Tj ET EMC"
                .into(),
            "/Span << /ActualText (outline) >> BDC 50 80 40 30 re f EMC".into(),
        ],
        HELVETICA,
        &[],
    );
    assert_eq!(text(&chars(&pdf, 0)), "\u{fb01}\u{20ac}");
    assert_eq!(text(&chars(&pdf, 1)), "f\u{e9}");
    let vector = chars(&pdf, 2);
    assert_eq!(text(&vector), "outline");
    assert_eq!(bounds(&vector[0]), Rect::new(50.0, 110.0, 90.0, 140.0));
}

fn type3(matrix: [f64; 6], width: f64, program: &str) -> Pdf {
    let matrix = matrix.map(|value| value.to_string()).join(" ");
    document(
        &["BT /F1 40 Tf 50 100 Td (A) Tj ET".into()],
        &format!(
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 800 900] \
             /FontMatrix [{matrix}] /CharProcs << /A 4 0 R >> \
             /Encoding << /Type /Encoding /Differences [65 /A] >> \
             /FirstChar 65 /LastChar 65 /Widths [{width}] /Resources << >> >>"
        ),
        &[stream(program)],
    )
}

#[test]
fn type3_boxes_follow_font_matrix_and_keep_zero_advance_ink() {
    for matrix in [
        [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
        [0.001, 0.0, 0.0, -0.001, 0.0, 0.0],
        [0.001, 0.0002, 0.0003, 0.001, 0.1, -0.2],
    ] {
        let pdf = type3(matrix, 0.0, "0 0 0 0 800 900 d1 100 200 300 400 re f");
        let extracted = chars(&pdf, 0);
        assert_eq!(
            text(&extracted),
            "A",
            "zero advance does not delete a visible glyph"
        );
        let [a, b, c, d, e, f] = matrix;
        let root = Affine::new([
            40.0 * a,
            -40.0 * b,
            40.0 * c,
            -40.0 * d,
            50.0 + 40.0 * e,
            120.0 - 40.0 * f,
        ]);
        let ink = root.transform_rect_bbox(Rect::new(100.0, 200.0, 400.0, 600.0));
        let actual = bounds(&extracted[0]);
        assert!(
            actual.inflate(0.001, 0.001).contains_rect(ink),
            "Type3 selection {actual:?} must contain ink {ink:?}"
        );
        assert!(actual.width() > 0.0 && actual.height() > 0.0);
    }
}

#[test]
fn colored_type3_without_declared_bounds_uses_charproc_geometry() {
    let pdf = type3(
        [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
        0.0,
        "0 0 d0 1 0 0 rg 100 200 300 400 re f",
    );
    let extracted = chars(&pdf, 0);
    assert_eq!(text(&extracted), "A");
    let actual = bounds(&extracted[0]);
    let expected = Rect::new(54.0, 96.0, 66.0, 112.0);
    assert!((actual.x0 - expected.x0).abs() < 0.001);
    assert!((actual.y0 - expected.y0).abs() < 0.001);
    assert!((actual.x1 - expected.x1).abs() < 0.001);
    assert!((actual.y1 - expected.y1).abs() < 0.001);
}

#[test]
fn glyphs_without_ink_get_boxes_from_their_advances() {
    // Hidden OCR layers over scanned pages use fonts whose glyph programs draw
    // nothing: there is no ink to measure, only the positions in the content
    // stream. Selecting such text used to paint nothing at all.
    let pdf = document(
        &["BT /F1 40 Tf 50 100 Td (AA) Tj ET".into()],
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
         /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /A 4 0 R >> \
         /Encoding << /Type /Encoding /Differences [65 /A] >> \
         /FirstChar 65 /LastChar 65 /Widths [600] /Resources << >> >>",
        &[stream("600 0 d0")],
    );
    let extracted = chars(&pdf, 0);
    assert_eq!(text(&extracted), "AA");
    let [first, second] = [&extracted[0], &extracted[1]];
    for ch in &extracted {
        assert!(ch.w > 0.0 && ch.h > 0.0, "no box to highlight: {ch:?}");
    }
    // 600 units of a 40-point em at 0.001: one glyph is 24 points wide.
    assert!((first.w - 24.0).abs() < 0.5, "advance width: {first:?}");
    assert!((first.h - 40.0).abs() < 1.0, "line height: {first:?}");
    assert!(
        (second.x - first.x - 24.0).abs() < 0.5,
        "the second glyph starts one advance on: {first:?} {second:?}"
    );
    // The box sits on the line: the 220-point page is flipped, so the baseline
    // written at y = 100 is at 120, with the ascender above it.
    assert!(
        (first.y - (120.0 - 0.82 * first.h)).abs() < 1.0,
        "ascender above the baseline: {first:?}"
    );
}

#[test]
fn glyphs_without_ink_keep_their_box_turned_with_the_line() {
    // The same empty font on a rotated page: the box follows the glyphs.
    let pdf = document(
        &["q 0 1 -1 0 200 60 cm BT /F1 40 Tf 0 0 Td (AA) Tj ET Q".into()],
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
         /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /A 4 0 R >> \
         /Encoding << /Type /Encoding /Differences [65 /A] >> \
         /FirstChar 65 /LastChar 65 /Widths [600] /Resources << >> >>",
        &[stream("600 0 d0")],
    );
    let extracted = chars(&pdf, 0);
    assert_eq!(text(&extracted), "AA");
    let [first, second] = [&extracted[0], &extracted[1]];
    for ch in &extracted {
        assert!(ch.w > 0.0 && ch.h > 0.0, "no box to highlight: {ch:?}");
    }
    assert!(
        (first.h - 24.0).abs() < 0.5 && (first.w - 40.0).abs() < 1.0,
        "a quarter turn swaps width and height: {first:?}"
    );
    assert!(
        (first.y - second.y - 24.0).abs() < 0.5 && (first.x - second.x).abs() < 0.5,
        "the next glyph runs up the page: {first:?} {second:?}"
    );
}

#[test]
fn malformed_tounicode_system_info_keeps_text_and_identical_artwork() {
    // HEPR 0.2.5 compatibility case: ToUnicode maps character codes to text;
    // its placeholder CIDSystemInfo must not suppress text or font artwork.
    // Exercise both the CMap program and its PDF stream dictionary, including
    // Type3 fonts used by the original DGN exporter report.
    let metadata = [
        "<< /Registry (Adobe) /Ordering (UCS) /Supplement 0 >>",
        "3 dict dup begin /Registry null def /Ordering null def /Supplement null def end",
        "<< /Registry 3 /Ordering false /Supplement /bad >>",
    ];
    for type3 in [false, true] {
        let font = if type3 {
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 600 700] \
             /FontMatrix [.001 0 0 .001 0 0] /CharProcs << /A 5 0 R >> \
             /Encoding << /Type /Encoding /Differences [65 /A] >> \
             /FirstChar 65 /LastChar 65 /Widths [600] /Resources << >> \
             /ToUnicode 4 0 R >>"
        } else {
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
             /Encoding /WinAnsiEncoding /ToUnicode 4 0 R >>"
        };
        let mut reference = None;
        for info in metadata {
            for stream_metadata in [
                "",
                "/CIDSystemInfo << /Registry null /Ordering null /Supplement null >>",
            ] {
                let data = format!(
                    "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
                     /CIDSystemInfo {info} def /CMapName /MetadataProbe def /CMapType 2 def \
                     1 begincodespacerange <00> <FF> endcodespacerange \
                     1 beginbfchar <41> <0035> endbfchar \
                     endcmap CMapName currentdict /CMap defineresource pop end end"
                );
                let mut extra = vec![
                    format!(
                        "<< /Length {} {stream_metadata} >>\nstream\n{data}\nendstream",
                        data.len(),
                    )
                    .into_bytes(),
                ];
                if type3 {
                    extra.push(stream("600 0 0 0 600 700 d1 0 0 400 700 re f"));
                }
                let pdf = document(
                    &["0.1 0.3 0.7 rg BT /F1 40 Tf 50 100 Td (A) Tj ET".into()],
                    font,
                    &extra,
                );
                assert_eq!(text(&chars(&pdf, 0)), "5", "type3={type3}, metadata={info}");
                let (scene, skipped, info) =
                    kitab_pdf_scene::device::compile_page_at(&pdf, 0, 1.0).unwrap();
                assert_eq!(skipped, 0);
                assert_eq!(info.diagnostics.fallback_reason(), None);
                assert!(!scene.items.is_empty());
                if let Some(reference) = &reference {
                    assert_eq!(
                        &scene, reference,
                        "metadata must not change glyph selection"
                    );
                } else {
                    reference = Some(scene);
                }
            }
        }
    }
}
