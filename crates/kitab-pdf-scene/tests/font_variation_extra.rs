//! Format 14 coverage using a tiny, generated SFNT instead of a platform font.
//! Input CID 42 deliberately differs from both the base (1) and variant (2) GID.

use hayro::hayro_interpret::font::{FontData, Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
    InterpreterSettings,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::BezPath;
use std::sync::Arc;

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0_u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

fn variation_font() -> Vec<u8> {
    // cmap format 12: U+0041 -> GID 1.
    let mut cmap = vec![0; 97];
    put_u16(&mut cmap, 2, 2);
    put_u16(&mut cmap, 4, 0); // Unicode platform.
    put_u16(&mut cmap, 6, 4); // Full Unicode repertoire.
    put_u32(&mut cmap, 8, 20);
    put_u16(&mut cmap, 12, 0);
    put_u16(&mut cmap, 14, 5); // Variation sequences.
    put_u32(&mut cmap, 16, 48);
    put_u16(&mut cmap, 20, 12);
    put_u32(&mut cmap, 24, 28);
    put_u32(&mut cmap, 32, 1);
    put_u32(&mut cmap, 36, 0x41);
    put_u32(&mut cmap, 40, 0x41);
    put_u32(&mut cmap, 44, 1);
    // Format 14 offsets are relative to the start of that subtable (48).
    put_u16(&mut cmap, 48, 14);
    put_u32(&mut cmap, 50, 49);
    put_u32(&mut cmap, 54, 2);
    cmap[58..61].copy_from_slice(&[0x00, 0xFE, 0x00]);
    put_u32(&mut cmap, 61, 32); // FE00: default UVS table.
    cmap[69..72].copy_from_slice(&[0x0E, 0x01, 0x00]);
    put_u32(&mut cmap, 76, 40); // E0100: non-default UVS table.
    put_u32(&mut cmap, 80, 1);
    cmap[84..87].copy_from_slice(&[0, 0, 0x41]);
    put_u32(&mut cmap, 88, 1);
    cmap[92..95].copy_from_slice(&[0, 0, 0x41]);
    put_u16(&mut cmap, 95, 2);

    let mut head = vec![0; 54];
    put_u32(&mut head, 0, 0x0001_0000);
    put_u32(&mut head, 12, 0x5F0F_3CF5);
    put_u16(&mut head, 18, 1000);
    put_u16(&mut head, 46, 8); // lowestRecPPEM.
    put_u16(&mut head, 48, 2); // fontDirectionHint.
    let mut hhea = vec![0; 36];
    put_u32(&mut hhea, 0, 0x0001_0000);
    put_u16(&mut hhea, 4, 800);
    put_u16(&mut hhea, 6, (-200_i16) as u16);
    put_u16(&mut hhea, 10, 600);
    put_u16(&mut hhea, 18, 1);
    put_u16(&mut hhea, 34, 3);
    let mut hmtx = vec![0; 12];
    for index in 0..3 {
        put_u16(&mut hmtx, index * 4, 600);
    }
    let mut maxp = vec![0; 32];
    put_u32(&mut maxp, 0, 0x0001_0000);
    put_u16(&mut maxp, 4, 3);
    put_u16(&mut maxp, 14, 1); // maxZones.
    let mut post = vec![0; 32];
    put_u32(&mut post, 0, 0x0003_0000);
    // Empty outlines are intentional: this fixture tests selection, not painting.
    let tables = [
        (*b"cmap", cmap),
        (*b"glyf", vec![0; 4]),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", vec![0; 8]),
        (*b"maxp", maxp),
        (*b"post", post),
    ];
    let mut sfnt = vec![0; 12 + 16 * tables.len()];
    put_u32(&mut sfnt, 0, 0x0001_0000);
    put_u16(&mut sfnt, 4, 8);
    put_u16(&mut sfnt, 6, 128);
    put_u16(&mut sfnt, 8, 3);
    let mut head_offset = 0;
    for (index, (tag, data)) in tables.iter().enumerate() {
        let offset = sfnt.len();
        let record = 12 + index * 16;
        sfnt[record..record + 4].copy_from_slice(tag);
        put_u32(&mut sfnt, record + 4, checksum(data));
        put_u32(&mut sfnt, record + 8, offset as u32);
        put_u32(&mut sfnt, record + 12, data.len() as u32);
        if tag == b"head" {
            head_offset = offset;
        }
        sfnt.extend_from_slice(data);
        while !sfnt.len().is_multiple_of(4) {
            sfnt.push(0);
        }
    }
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&sfnt));
    put_u32(&mut sfnt, head_offset + 8, adjustment);
    sfnt
}

fn stream(text: &str) -> Vec<u8> {
    format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()).into_bytes()
}

fn document(unicode_hex: &str) -> Pdf {
    let unicode = stream(&format!(
        "begincmap /CMapType 2 def /CMapName /VariationUnicode def\n\
         1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
         1 beginbfchar <002A> <{unicode_hex}> endbfchar endcmap"
    ));
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
          /Resources << /Font << /F1 4 0 R >> >> /Contents 8 0 R >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type0 /BaseFont /GeneratedVariationFont \
          /Encoding /Identity-H /DescendantFonts [5 0 R] /ToUnicode 7 0 R >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /GeneratedVariationFont \
          /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
          /FontDescriptor 6 0 R /CIDToGIDMap /Identity /DW 600 >>"
            .to_vec(),
        b"<< /Type /FontDescriptor /FontName /GeneratedVariationFont /Flags 4 \
          /FontBBox [0 -200 1000 800] /ItalicAngle 0 /Ascent 800 /Descent -200 \
          /CapHeight 700 /StemV 80 >>"
            .to_vec(),
        unicode,
        stream("BT /F1 20 Tf 20 50 Td <002A> Tj ET"),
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
    Pdf::new(bytes).expect("generated variation PDF")
}

#[derive(Default)]
struct Capture(Vec<(u32, Option<BfString>)>);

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
        if run.is_text_extraction_pass() {
            for glyph in run.glyphs() {
                let Glyph::Outline(outline) = &**glyph else {
                    panic!("expected SFNT outline glyph");
                };
                self.0
                    .push((outline.glyph_id().to_u32(), glyph.as_unicode()));
            }
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

#[test]
fn sfnt_format14_variant_precedes_base_and_preserves_the_logical_sequence() {
    let bytes = variation_font();
    // Independent existing parser checks the generated fixture before hayro uses it.
    let face = ttf_parser::Face::parse(&bytes, 0).expect("minimal SFNT parses");
    assert_eq!(face.glyph_index('A'), Some(ttf_parser::GlyphId(1)));
    assert_eq!(
        face.glyph_variation_index('A', '\u{FE00}'),
        Some(ttf_parser::GlyphId(1))
    );
    assert_eq!(
        face.glyph_variation_index('A', '\u{E0100}'),
        Some(ttf_parser::GlyphId(2))
    );
    assert_eq!(face.glyph_variation_index('A', '\u{FE01}'), None);
    let font_data: FontData = Arc::new(bytes);
    for (hex, expected_gid, expected_text) in [
        ("0041", 1, BfString::Char('A')),
        ("0041FE00", 1, BfString::String("A\u{FE00}".into())),
        ("0041DB40DD00", 2, BfString::String("A\u{E0100}".into())),
        ("0041FE01", 1, BfString::String("A\u{FE01}".into())),
    ] {
        let pdf = document(hex);
        let page = &pdf.pages()[0];
        let cache = InterpreterCache::new();
        let substitute = font_data.clone();
        let settings = InterpreterSettings {
            font_resolver: Arc::new(move |_| Some((substitute.clone(), 0))),
            ..InterpreterSettings::default()
        };
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            page.intersected_crop_box().to_kurbo(),
            &cache,
            page.xref(),
            settings,
        );
        let mut capture = Capture::default();
        hayro::hayro_interpret::interpret_page(page, &mut context, &mut capture);
        assert_eq!(
            capture.0,
            [(expected_gid, Some(expected_text))],
            "mapping {hex}"
        );
    }
}
