//! Type0 initial and per-character queries inherit the descendant descriptor.
use hayro::hayro_interpret::font::{FallbackFontQuery, FontData, FontQuery, FontStretch};
use hayro::hayro_interpret::hayro_cmap::CidFamily;
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
    InterpreterSettings,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::BezPath;
use std::sync::{Arc, Mutex};

#[path = "support/cmap_font.rs"]
mod cmap_font;

fn stream(text: &str) -> Vec<u8> {
    format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()).into_bytes()
}

fn document(family: &str) -> Pdf {
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 8 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+DocumentFace /Encoding /Identity-H /DescendantFonts [5 0 R] /ToUnicode 7 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /ABCDEF+DescendantFace /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 5 >> /FontDescriptor 6 0 R /DW 600 >>".to_vec(),
        format!("<< /Type /FontDescriptor /FontName /ABCDEF+DescendantFace /FontFamily {family} /FontStretch /Condensed /FontWeight 650 /Flags 131139 /FontBBox [0 -200 1000 800] /ItalicAngle -10 /Ascent 800 /Descent -200 /CapHeight 700 /StemV 80 >>").into_bytes(),
        stream("begincmap /CMapType 2 def /CMapName /DescriptorUnicode def 1 begincodespacerange <0000> <FFFF> endcodespacerange 2 beginbfchar <0001> <0041> <0002> <0042> endbfchar endcmap"),
        stream("BT /F1 20 Tf 20 50 Td <00010002> Tj ET"),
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
    Pdf::new(bytes).expect("self-contained descendant descriptor fixture")
}

struct EmptyDevice;
impl<'a> Device<'a> for EmptyDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _: hayro::hayro_interpret::BlendMode,
    ) {
    }
    fn draw_glyph_run(
        &mut self,
        _: &hayro::hayro_interpret::font::GlyphRun<'_, 'a>,
        _: DrawProps<'a>,
        _: &DrawMode,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn queries(family: &str) -> Vec<FallbackFontQuery> {
    let primary: FontData = Arc::new(cmap_font::font('A', 600));
    let secondary: FontData = Arc::new(cmap_font::font('B', 600));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let settings = InterpreterSettings {
        font_resolver: Arc::new(move |query| {
            let FontQuery::Fallback(query) = query else {
                panic!("fixture must request an uninstalled substitute");
            };
            seen.lock().unwrap().push(query.clone());
            Some((
                if query.required_unicode.is_some() {
                    secondary.clone()
                } else {
                    primary.clone()
                },
                0,
            ))
        }),
        ..InterpreterSettings::default()
    };
    let pdf = document(family);
    let page = &pdf.pages()[0];
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        page.intersected_crop_box().to_kurbo(),
        &cache,
        page.xref(),
        settings,
    );
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut EmptyDevice);
    let result = requests.lock().unwrap().clone();
    result
}

#[test]
fn type0_initial_and_character_queries_inherit_the_descendant_descriptor() {
    let queries = queries("(Edge Serif Family)");
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].required_unicode, None);
    assert_eq!(queries[1].required_unicode, Some('B'));
    for query in queries {
        assert_eq!(query.post_script_name.as_deref(), Some("DocumentFace"));
        assert_eq!(query.font_name.as_deref(), Some("DescendantFace"));
        assert_eq!(query.font_family.as_deref(), Some("Edge Serif Family"));
        assert_eq!(query.font_weight, 650);
        assert!(matches!(query.font_stretch, FontStretch::Condensed));
        assert!(query.is_fixed_pitch);
        assert!(query.is_serif);
        assert!(query.is_italic);
        assert!(query.is_small_cap);
        let collection = query.character_collection.unwrap();
        assert_eq!(collection.family, CidFamily::AdobeGB1);
        assert_eq!(collection.supplement, 5);
    }
}

#[test]
fn a_name_font_family_keeps_the_existing_lenient_descriptor_support() {
    let queries = queries("/LegacyFamily");
    assert_eq!(queries.len(), 2);
    assert!(
        queries
            .iter()
            .all(|query| query.font_family.as_deref() == Some("LegacyFamily"))
    );
}
