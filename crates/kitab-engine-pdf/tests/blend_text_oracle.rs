//! Text blending against independent MuPDF, comparing shared opaque interiors.
use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::{device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_ui::engine::DocEngine;
use std::sync::atomic::{AtomicU64, Ordering};

const MODES: [&str; 16] = [
    "Normal",
    "Multiply",
    "Screen",
    "Overlay",
    "Darken",
    "Lighten",
    "ColorDodge",
    "ColorBurn",
    "HardLight",
    "SoftLight",
    "Difference",
    "Exclusion",
    "Hue",
    "Saturation",
    "Color",
    "Luminosity",
];

fn stream(dict: &str, content: &str) -> Vec<u8> {
    format!(
        "<< {dict} /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
    .into_bytes()
}
fn fixture(mode: &str, text: &str, masked: bool, control: bool) -> Vec<u8> {
    let background = if control { "1 g" } else { "0.65 0.3 0.8 rg" };
    let paint = if control {
        "0 g 0 G"
    } else {
        "0.2 0.7 0.4 rg 0.2 0.7 0.4 RG"
    };
    let blend = if control { "" } else { "/B gs" };
    let mask = if masked { "/Mask gs" } else { "" };
    let resources = format!(
        "<< /Font << /F 5 0 R >> /ExtGState << /B << /BM /{mode} >> \
        /Mask << /SMask << /S /Luminosity /G 6 0 R >> >> >> >>"
    );
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 100] /Resources {resources} /Contents 4 0 R >>").into_bytes(),
        stream("", &format!("{background} 0 0 120 100 re f {blend} {mask} {paint} 4 w {text}")),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 72 /LastChar 72 /Widths [722] >>".to_vec(),
        stream("/Type /XObject /Subtype /Form /BBox [0 0 120 100] /Group << /S /Transparency /I true /CS /DeviceRGB >> /Resources << >>", "0.5 g 0 0 120 100 re f"),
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
fn native(bytes: &[u8]) -> Vec<u8> {
    let pdf = Pdf::new(bytes.to_vec()).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(info.diagnostics.fallback_reason(), None);
    render_scene(&scene, &SceneOptions::default())
        .data_as_u8_slice()
        .to_vec()
}
fn mupdf(bytes: &[u8]) -> Vec<u8> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kitab-blend-text-oracle-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    let engine = MupdfEngine::new(1);
    let (doc, _) = engine.open(&path, None).unwrap();
    let result = engine
        .render(
            doc,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .unwrap()
        .unwrap();
    engine.close(doc);
    remove_when_released(&path);
    assert_eq!((result.width, result.height), (120, 100));
    let mut rgba = result.bgra;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    rgba
}
fn black(pixels: &[u8], x: usize, y: usize) -> bool {
    pixels[(y * 120 + x) * 4..(y * 120 + x) * 4 + 3]
        .iter()
        .all(|v| *v <= 2)
}
fn compare_text(text: &str) {
    let bytes = fixture("Normal", text, false, true);
    let controls = [native(&bytes), mupdf(&bytes)];
    let mut interiors = Vec::new();
    for y in 1..99 {
        for x in 1..119 {
            if controls.iter().all(|pixels| {
                (y - 1..=y + 1).all(|yy| (x - 1..=x + 1).all(|xx| black(pixels, xx, yy)))
            }) {
                interiors.push((y * 120 + x) * 4);
            }
        }
    }
    assert!(
        interiors.len() > 40,
        "the fixture needs shared opaque glyph interiors"
    );
    for mode in MODES {
        let bytes = fixture(mode, text, false, false);
        let actual = native(&bytes);
        let reference = mupdf(&bytes);
        for offset in &interiors {
            for (a, b) in actual[*offset..*offset + 4]
                .iter()
                .zip(&reference[*offset..*offset + 4])
            {
                assert!(
                    a.abs_diff(*b) <= 5,
                    "{mode}: text {text}, offset {offset}, native {:?}, MuPDF {:?}",
                    &actual[*offset..*offset + 4],
                    &reference[*offset..*offset + 4]
                );
            }
        }
    }
}
#[test]
fn sixteen_modes_on_filled_outline_text_match_mupdf() {
    compare_text("BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET");
}
#[test]
fn sixteen_modes_on_tr2_fill_and_stroke_match_mupdf() {
    compare_text("BT /F 64 Tf 2 Tr 20 20 Td (H) Tj ET");
}
#[test]
fn sixteen_modes_on_overlapping_tj_glyphs_match_mupdf() {
    compare_text("BT /F 64 Tf 0 Tr 20 20 Td [(H) 722 (H)] TJ ET");
}
fn remove_when_released(path: &std::path::Path) {
    for _ in 0..200 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    std::fs::remove_file(path).unwrap();
}
#[test]
fn blended_text_with_a_show_mask_is_a_supported_source() {
    for mode in MODES.into_iter().filter(|mode| *mode != "Normal") {
        for rendering in [0, 2] {
            let bytes = fixture(
                mode,
                &format!("BT /F 64 Tf {rendering} Tr 20 20 Td (H) Tj ET"),
                true,
                false,
            );
            let pdf = Pdf::new(bytes).unwrap();
            let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
            assert_eq!(skipped, 0, "{mode}/Tr{rendering}");
            assert_eq!(info.diagnostics.fallback_reason(), None);
        }
    }
}
