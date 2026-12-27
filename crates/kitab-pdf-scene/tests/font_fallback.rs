//! Windows system-font regressions. PDFs are built in memory; no book fixtures.
//! Missing Windows CJK fonts fail these tests rather than silently skipping them.
#![cfg(windows)]

use hayro::hayro_interpret::hayro_cmap::{BfString, CMap, CidFamily, load_embedded};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{BezPath, Shape};
use kitab_pdf_scene::text::extract_text;
use kitab_pdf_scene::text::reading_chars;
use kitab_pdf_scene::{Item, PageScene};

fn stream(text: &str) -> Vec<u8> {
    format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()).into_bytes()
}

fn document(
    name: &str,
    ordering: &str,
    text: &str,
    codes: &[u16],
    to_unicode: bool,
    vertical: bool,
) -> Pdf {
    assert_eq!(text.chars().count(), codes.len());
    let mappings = text
        .chars()
        .zip(codes)
        .map(|(ch, code)| {
            let mut utf16 = [0; 2];
            let unicode = ch
                .encode_utf16(&mut utf16)
                .iter()
                .map(|unit| format!("{unit:04X}"))
                .collect::<String>();
            format!("<{code:04X}> <{unicode}>")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let cmap = format!(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /FallbackRegression def /CMapType 2 def\n\
         1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
         {} beginbfchar\n{mappings}\nendbfchar\n\
         endcmap CMapName currentdict /CMap defineresource pop end end",
        codes.len(),
    );
    let encoded = codes
        .iter()
        .map(|code| format!("{code:04X}"))
        .collect::<String>();
    let encoding = if vertical { "Identity-V" } else { "Identity-H" };
    let unicode_ref = if to_unicode { "/ToUnicode 7 0 R" } else { "" };
    let content = if vertical {
        format!("BT /F1 36 Tf 120 190 Td <{encoded}> Tj ET")
    } else {
        format!("BT /F1 36 Tf 40 130 Td <{encoded}> Tj ET")
    };
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 220] \
          /Resources << /Font << /F1 4 0 R >> >> /Contents 8 0 R >>"
            .to_vec(),
        format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /{name} /Encoding /{encoding} \
             /DescendantFonts [5 0 R] {unicode_ref} >>"
        )
        .into_bytes(),
        format!(
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{name} \
             /CIDSystemInfo << /Registry (Adobe) /Ordering ({ordering}) /Supplement 0 >> \
             /FontDescriptor 6 0 R /DW 1000 /CIDToGIDMap /Identity >>"
        )
        .into_bytes(),
        format!(
            "<< /Type /FontDescriptor /FontName /{name} /Flags 4 \
             /FontBBox [0 -200 1000 1000] /ItalicAngle 0 /Ascent 880 /Descent -120 \
             /CapHeight 880 /StemV 80 >>"
        )
        .into_bytes(),
        stream(&cmap),
        stream(&content),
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
    Pdf::new(bytes).expect("valid self-contained Type0 font fixture")
}

fn assert_ink_and_text(pdf: &Pdf, expected: &str) -> Vec<BezPath> {
    let (scene, skipped) = kitab_pdf_scene::device::compile_page(pdf, 0).unwrap();
    assert_eq!(skipped, 0, "font fallback must not skip painting");
    let outlines = scene
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Glyph {
                outline, transform, ..
            } => {
                let bounds = transform.transform_rect_bbox(outline.bounding_box());
                assert!(
                    bounds.is_finite() && bounds.width() > 1.0 && bounds.height() > 1.0,
                    "empty/missing substitute outline: {bounds:?}"
                );
                assert!(outline.segments().count() > 3, "missing glyph ink");
                Some(outline.as_ref().clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        outlines.len(),
        expected.chars().count(),
        "all characters draw"
    );
    if outlines.len() > 1 {
        assert!(
            outlines.windows(2).any(|pair| pair[0] != pair[1]),
            "different CJK characters must not all use the same .notdef glyph"
        );
    }
    let extracted = extract_text(pdf, 0).unwrap();
    let text = extracted.iter().map(|ch| ch.ch).collect::<String>();
    assert_eq!(
        text, expected,
        "drawing and extraction must resolve the same font"
    );
    assert!(extracted.iter().all(|ch| ch.w > 1.0 && ch.h > 1.0));
    outlines
}

const COLLECTIONS: [(&str, &str, &str, CidFamily); 4] = [
    ("STSong-Light", "GB1", "中文", CidFamily::AdobeGB1),
    ("MSung-Light", "CNS1", "漢字", CidFamily::AdobeCNS1),
    ("HeiseiMin-W3", "Japan1", "日本あ", CidFamily::AdobeJapan1),
    (
        "HYSMyeongJo-Medium",
        "Korea1",
        "한글",
        CidFamily::AdobeKorea1,
    ),
];

#[test]
fn unembedded_cjk_collections_draw_and_extract() {
    for (name, ordering, text, _) in &COLLECTIONS {
        let codes = (1..=text.chars().count() as u16).collect::<Vec<_>>();
        let pdf = document(name, ordering, text, &codes, true, false);
        assert_ink_and_text(&pdf, text);
    }
}

#[test]
fn unknown_identity_font_uses_a_unicode_system_substitute() {
    let pdf = document(
        "UninstalledBookFont",
        "Identity",
        "中文",
        &[1, 2],
        true,
        false,
    );
    assert_ink_and_text(&pdf, "中文");
}

#[test]
fn system_postscript_and_family_names_are_honored() {
    let song = document("SimSun", "GB1", "中文", &[1, 2], true, false);
    let gothic = document("SimHei", "GB1", "中文", &[1, 2], true, false);
    let song = assert_ink_and_text(&song, "中文");
    let gothic = assert_ink_and_text(&gothic, "中文");
    assert_ne!(
        song, gothic,
        "named Song and Hei fonts must not share a generic substitute"
    );
    // NSimSun is a second face in simsun.ttc on Windows.
    let second_face = document("NSimSun", "GB1", "中文", &[1, 2], true, false);
    assert_ink_and_text(&second_face, "中文");
}

fn predefined_cids(text: &str, family: &CidFamily) -> Vec<u16> {
    let name = family.unicode_cmap().expect("CJK Unicode CMap");
    let cmap = CMap::parse(
        load_embedded(name).expect("embedded Unicode CMap"),
        load_embedded,
    )
    .expect("parse predefined Unicode CMap");
    let inverse_name = family.ucs2_cmap().expect("CJK CID to Unicode CMap");
    let inverse = CMap::parse(
        load_embedded(inverse_name).expect("embedded CID to Unicode CMap"),
        load_embedded,
    )
    .expect("parse predefined CID to Unicode CMap");
    text.chars()
        .map(|ch| {
            let mut units = [0; 2];
            let units = ch.encode_utf16(&mut units);
            let code = units
                .iter()
                .fold(0u32, |code, unit| (code << 16) | u32::from(*unit));
            let cid = cmap
                .lookup_cid_code(code, (units.len() * 2) as u8)
                .expect("predefined CJK character CID");
            assert_eq!(inverse.lookup_bf_string(cid), Some(BfString::Char(ch)));
            u16::try_from(cid).expect("valid PDF CID")
        })
        .collect()
}

#[test]
fn missing_to_unicode_uses_the_cid_collection_ucs2_map() {
    for (name, ordering, text, family) in &COLLECTIONS {
        let codes = predefined_cids(text, family);
        let pdf = document(name, ordering, text, &codes, false, false);
        assert_ink_and_text(&pdf, text);
    }
}

#[test]
fn vertical_cjk_retains_outlines_and_vertical_positions() {
    let pdf = document("STSong-Light", "GB1", "中文", &[1, 2], true, true);
    assert_ink_and_text(&pdf, "中文");
    let chars = extract_text(&pdf, 0).unwrap();
    let reading = kitab_pdf_scene::text::reading_chars(&pdf, 0).unwrap();
    assert!(
        chars[1].y > chars[0].y + 20.0,
        "vertical advance must move down the page"
    );
    assert!(
        (chars[1].x - chars[0].x).abs() < 15.0,
        "same vertical column"
    );
    assert!(reading.iter().all(|ch| ch.vertical));
    assert_eq!(reading.len(), 2);
    assert!(
        reading[0].y < reading[1].y,
        "characters follow vertical advance"
    );
    assert_eq!(
        reading[0].line, reading[1].line,
        "one vertical column is one line"
    );
    assert_eq!(PageScene::compile(&pdf, 0).unwrap().width, 360.0);
}

#[test]
fn supplied_vertical_fixture_has_rotated_text_axes() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../061e75b55d36b6084c8c5f5b75b87786ee7ad9f7.pdf");
    if !path.is_file() {
        return;
    }
    let pdf = Pdf::new(std::fs::read(path).unwrap()).unwrap();
    let chars = reading_chars(&pdf, 0).unwrap();
    let vertical = chars.iter().filter(|ch| ch.vertical).count();
    assert!(
        vertical > 500,
        "rotated columns were not detected: {vertical}"
    );
    let first_line = chars
        .iter()
        .filter(|ch| ch.line == chars[0].line)
        .collect::<Vec<_>>();
    assert!(first_line.windows(2).all(|pair| pair[0].y <= pair[1].y));
}
