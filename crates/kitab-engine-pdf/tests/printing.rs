//! Print raster and vector requests through the router used by the reader.

#[test]
fn vector_export_routes_the_open_document_and_preserves_searchable_text() {
    use kitab_print::{
        PageSize,
        layout::{self, PaperGeometry, PrintSettings, Rect},
    };
    let path = fixture("vector-router");
    let out = TestPdf(
        path.0
            .with_file_name(format!("kitab-vector-router-{}.pdf", std::process::id())),
    );
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, _) = engine.open(&path.0, None).unwrap();
    let plan = layout::plan(
        &[(1, PageSize { w: 128.0, h: 64.0 })],
        PaperGeometry {
            width_pt: 128.0,
            height_pt: 64.0,
            printable: Rect {
                x: 0.0,
                y: 0.0,
                w: 128.0,
                h: 64.0,
            },
        },
        &PrintSettings::default(),
    )
    .unwrap();
    std::fs::write(&out.0, b"existing destination").unwrap();
    assert!(
        !engine
            .export_print_pdf_when(doc, &plan, false, &out.0, Arc::new(|| false))
            .unwrap()
    );
    assert_eq!(std::fs::read(&out.0).unwrap(), b"existing destination");
    assert!(
        engine
            .export_print_pdf_when(doc, &plan, true, &out.0, Arc::new(|| true))
            .is_err()
    );
    engine.set_generation(doc, 42);
    assert!(
        engine
            .export_print_pdf_when(doc, &plan, false, &out.0, Arc::new(|| true))
            .unwrap()
    );
    let reader = MupdfEngine::new(1);
    let (saved, info) = reader.open(&out.0, None).unwrap();
    assert_eq!(info.page_count, 1);
    assert!(reader.page_text(saved, 0).unwrap().contains("Print text"));
    let pixels = print(&reader, saved, request(0, 1.0));
    assert_eq!((pixels.width, pixels.height), (128, 64));
    reader.close(saved);
    let before = std::fs::read(&out.0).unwrap();
    engine.close(doc);
    assert!(
        !engine
            .export_print_pdf_when(doc, &plan, false, &out.0, Arc::new(|| true))
            .unwrap()
    );
    assert_eq!(std::fs::read(&out.0).unwrap(), before);
}

use kitab_core::text_contrast::{set_text_contrast, text_contrast};
use kitab_core::{
    Bitmap, ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, TilePx,
};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::{DocEngine, DocHandle};
use std::path::PathBuf;
use std::sync::Arc;

struct TestPdf(PathBuf);

impl Drop for TestPdf {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    [
        format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).as_bytes(),
        data,
        b"\nendstream",
    ]
    .concat()
}

/// Three pages exercise image sampling, text contrast, and large source rasters.
fn fixture(name: &str) -> TestPdf {
    let mut rgb = Vec::new();
    for y in 0..64 {
        for x in 0..128 {
            let pixel = if x % 2 == 0 {
                [255, y * 4, 0]
            } else {
                [0, y * 4, 255]
            };
            rgb.extend_from_slice(&pixel);
        }
    }
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 6 0 R 9 0 R] /Count 3 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 128 64] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
        stream("", b"q 128 0 0 64 0 0 cm /Im Do Q"),
        stream(
            "/Type /XObject /Subtype /Image /Width 128 /Height 64 /ColorSpace /DeviceRGB /BitsPerComponent 8",
            &rgb,
        ),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 128 64] /Resources << /Font << /F1 8 0 R >> >> /Contents 7 0 R >>".to_vec(),
        stream("", b"0 g BT /F1 13 Tf 12 24 Td (Print text) Tj ET"),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 1200 1600] /Resources << >> /Contents 10 0 R >>".to_vec(),
        stream("", b"1 0 0 rg 1128 72 36 36 re f"),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    let size = offsets.len() + 1;
    pdf.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    let path =
        std::env::temp_dir().join(format!("kitab-printing-{name}-{}.pdf", std::process::id()));
    std::fs::write(&path, pdf).unwrap();
    TestPdf(path)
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

fn print(engine: &dyn DocEngine, doc: DocHandle, req: RenderRequest) -> Bitmap {
    engine
        .render_print_when(doc, req, Arc::new(|| true))
        .unwrap()
        .expect("print raster")
}

fn pixel(bitmap: &Bitmap, x: u32, y: u32) -> &[u8] {
    let offset = ((y * bitmap.width + x) * 4) as usize;
    &bitmap.bgra[offset..offset + 4]
}

struct RestoreTextContrast((f32, f32));

impl Drop for RestoreTextContrast {
    fn drop(&mut self) {
        let (gamma, gain) = self.0;
        set_text_contrast(gamma, gain);
    }
}

#[test]
fn print_is_neutral_and_screen_settings_still_apply_to_screen_rendering() {
    let path = fixture("settings");
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, _) = engine.open(&path.0, None).unwrap();
    let image = request(0, 0.3125);
    let text = request(1, 1.0);

    let _restore_contrast = RestoreTextContrast(text_contrast());
    set_text_contrast(1.0, 1.0);
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Full,
        scaling: ImageScaling::Bilinear,
    });
    let screen_image = engine.render(doc, image).unwrap().unwrap();
    let screen_text = engine.render(doc, text).unwrap().unwrap();
    let print_image = print(&engine, doc, image);
    let print_text = print(&engine, doc, text);
    assert_eq!(pixel(&print_text, 0, 0), &[255, 255, 255, 255]);
    assert!(print_text.bgra.chunks_exact(4).any(|p| p[0] < 128));

    let mupdf = MupdfEngine::new(1);
    let (original, _) = mupdf.open(&path.0, None).unwrap();
    assert_eq!(print_image, mupdf.render(original, image).unwrap().unwrap());
    assert_eq!(print_text, mupdf.render(original, text).unwrap().unwrap());
    mupdf.close(original);

    set_text_contrast(0.3, 2.0);
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::Full,
        scaling: ImageScaling::Nearest,
    });
    engine.set_generation(doc, 7);

    assert_eq!(print_image, print(&engine, doc, image));
    assert_eq!(print_text, print(&engine, doc, text));
    assert!(engine.render(doc, image).unwrap().is_none());
    let fresh_image = RenderRequest {
        generation: 7,
        ..image
    };
    let fresh_text = RenderRequest {
        generation: 7,
        ..text
    };
    assert!(screen_image != engine.render(doc, fresh_image).unwrap().unwrap());
    if std::env::var_os("KITAB_PDF_TEXT_GAMMA").is_none()
        || std::env::var_os("KITAB_PDF_TEXT_GAIN").is_none()
    {
        assert!(screen_text != engine.render(doc, fresh_text).unwrap().unwrap());
    }
    engine.close(doc);
}

#[test]
fn print_uses_the_requested_dpi_and_clips_the_rotated_source_tile_to_the_page() {
    let path = fixture("dpi");
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, _) = engine.open(&path.0, None).unwrap();
    let full = RenderRequest {
        rotation: 90,
        ..request(2, 600.0 / 72.0)
    };

    // This band fits in 64 MiB as BGRA alone. Its RGB pixmap takes it over budget.
    let over_budget = RenderRequest {
        tile: Some(TilePx {
            x: 0,
            y: 0,
            w: 13_334,
            h: 768,
        }),
        ..full
    };
    assert!(
        engine
            .render_print_when(doc, over_budget, Arc::new(|| false))
            .unwrap()
            .is_none()
    );
    let error = engine
        .render_print_when(doc, over_budget, Arc::new(|| true))
        .unwrap_err();
    assert!(error.contains("over the print bitmap limit"), "{error}");

    // The rotated 600 dpi source is 13,334 × 10,000. Its last 512-row band
    // starts at y=9,600 and extends beyond both the page's right and bottom.
    let tile = TilePx {
        x: 0,
        y: 9_600,
        w: 13_351,
        h: 512,
    };
    let bitmap = print(
        &engine,
        doc,
        RenderRequest {
            tile: Some(tile),
            ..full
        },
    );
    assert_eq!((bitmap.width, bitmap.height), (13_334, 400));
    assert_eq!(bitmap.bgra.len(), 13_334 * 400 * 4);
    // Clockwise rotation places the red rectangle at x=600..900, y=9400..9700.
    assert_eq!(pixel(&bitmap, 700, 40), &[0, 0, 255, 255]);
    assert_eq!(pixel(&bitmap, 1_000, 40), &[255, 255, 255, 255]);
    engine.close(doc);
}

#[test]
fn mupdf_print_skips_cancelled_and_closed_jobs_and_ignores_view_generation() {
    let path = fixture("cancel");
    let engine = MupdfEngine::new(1);
    let (doc, _) = engine.open(&path.0, None).unwrap();
    let req = request(1, 1.0);
    engine.set_generation(doc, 12);

    assert!(engine.render(doc, req).unwrap().is_none());
    assert!(
        engine
            .render_print_when(doc, req, Arc::new(|| false))
            .unwrap()
            .is_none()
    );
    let caller = std::thread::current().id();
    let wanted_until_worker = Arc::new(move || std::thread::current().id() == caller);
    assert!(
        engine
            .render_print_when(doc, req, wanted_until_worker)
            .unwrap()
            .is_none()
    );
    assert_eq!(print(&engine, doc, req).width, 128);
    engine.close(doc);
    assert!(
        engine
            .render_print_when(doc, req, Arc::new(|| true))
            .unwrap()
            .is_none()
    );
}
