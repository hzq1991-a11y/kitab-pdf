//! MRC scans keep fine text in a mask whose grid can dwarf the colour image.
#![cfg(windows)]
use kitab_core::{ImageDecodeQuality, ImageRenderSettings, ImageScaling, RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::PdfSceneEngine;
use kitab_pdf_scene::{Item, device::compile_page_at, hayro_syntax::Pdf};
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn stream(dictionary: &str, data: &[u8]) -> Vec<u8> {
    [
        format!("<< {dictionary} /Length {} >>\nstream\n", data.len()).as_bytes(),
        data,
        b"\nendstream",
    ]
    .concat()
}
fn fixture(
    rgb: bool,
    mask_size: (u32, u32),
    invert: bool,
    fractional: bool,
    opaque: bool,
) -> Vec<u8> {
    let content = if fractional {
        "q 95.5 0 0 71.5 16.25 14.25 cm /Im Do Q"
    } else {
        "q 96 0 0 72 16 14 cm /Im Do Q"
    };
    fixture_grids(rgb, (4, 3), mask_size, invert, opaque, content)
}
fn fixture_grids(
    rgb: bool,
    color_size: (u32, u32),
    mask_size: (u32, u32),
    invert: bool,
    opaque: bool,
    content: &str,
) -> Vec<u8> {
    let (cw, ch) = color_size;
    let (mw, mh) = mask_size;
    let colors = if rgb {
        [40, 100, 160].repeat((cw * ch) as usize)
    } else {
        vec![64; (cw * ch) as usize]
    };
    let mask: Vec<u8> = (0..mh)
        .flat_map(|y| {
            (0..mw).map(move |x| {
                let on = opaque || ink(x, y);
                if on ^ invert { 255 } else { 0 }
            })
        })
        .collect();
    // (0,0) is an unmasked control with the same image rectangle.
    let smask = if mw == 0 { "" } else { "/SMask 6 0 R" };
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 128 100] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
        stream("", content.as_bytes()),
        stream(&format!("/Type /XObject /Subtype /Image /Width {cw} /Height {ch} /ColorSpace /{} /BitsPerComponent 8 {smask}", if rgb { "DeviceRGB" } else { "DeviceGray" }), &colors),
        stream(&format!("/Type /XObject /Subtype /Image /Width {mw} /Height {mh} /ColorSpace /DeviceGray /BitsPerComponent 8 {}", if invert { "/Decode [1 0]" } else { "" }), &mask),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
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
fn ink(x: u32, y: u32) -> bool {
    x % 12 == 2 || x % 12 == 3 || y % 12 == 5 || y % 12 == 6
}
struct TestPdf(PathBuf);
impl TestPdf {
    fn new(bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kitab-mrc-{}-{}.pdf",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, bytes).unwrap();
        Self(path)
    }
}
impl Drop for TestPdf {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
fn request(scale: f32, tile: Option<TilePx>) -> RenderRequest {
    RenderRequest {
        page: 0,
        scale,
        rotation: 0,
        tile,
        generation: 0,
    }
}
fn compare(a: &[u8], b: &[u8], label: &str) {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let mean = sum as f64 / a.len() as f64;
    assert!(mean < 1.5, "{label}: mean={mean:.4}");
}

/// MuPDF may choose nearest for a coarse mask axis, whereas the native image
/// sampler uses bilinear. Compare all common solid interiors without moving the
/// global threshold; the fully fine grid also keeps the whole-image gate.
fn compare_interiors(a: &[u8], b: &[u8], width: u32, mask: (u32, u32), scale: f32) {
    let (mw, mh) = mask;
    let s = f64::from(scale);
    let mut checked = 0;
    let mut ink_checked = 0;
    for y in (15.0 * s) as u32..(85.0 * s) as u32 {
        for x in (17.0 * s) as u32..(111.0 * s) as u32 {
            let fx = ((f64::from(x) + 0.5 - 16.0 * s) / (96.0 * s) * f64::from(mw) - 0.5)
                .clamp(0.0, f64::from(mw - 1));
            let fy = ((f64::from(y) + 0.5 - 14.0 * s) / (72.0 * s) * f64::from(mh) - 0.5)
                .clamp(0.0, f64::from(mh - 1));
            let x0 = fx.floor() as u32;
            let y0 = fy.floor() as u32;
            let samples = [
                ink(x0, y0),
                ink((x0 + 1).min(mw - 1), y0),
                ink(x0, (y0 + 1).min(mh - 1)),
                ink((x0 + 1).min(mw - 1), (y0 + 1).min(mh - 1)),
            ];
            if !samples.iter().all(|v| *v == samples[0]) {
                continue;
            }
            let p = ((y * width + x) * 4) as usize;
            assert!(
                a[p..p + 4]
                    .iter()
                    .zip(&b[p..p + 4])
                    .all(|(a, b)| a.abs_diff(*b) <= 2),
                "mask={mask:?} scale={scale} solid ({x},{y}) {:?} vs {:?}",
                &a[p..p + 4],
                &b[p..p + 4]
            );
            checked += 1;
            ink_checked += usize::from(samples[0]);
        }
    }
    assert!(
        checked > 50 && ink_checked > 2,
        "must actually check fine opaque strokes"
    );
}

#[test]
fn higher_resolution_alpha_preserves_thin_ink_for_rgb_and_gray() {
    for rgb in [false, true] {
        for mask_size in [(96, 72), (96, 3), (4, 72)] {
            for invert in [false, true] {
                let bytes = fixture(rgb, mask_size, invert, false, false);
                let file = TestPdf::new(&bytes);
                let pdf = Pdf::new(bytes).unwrap();
                let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
                assert_eq!(skipped, 0);
                assert_eq!(info.diagnostics.fallback_reason(), None);
                let image = scene
                    .items
                    .iter()
                    .find_map(|item| match item {
                        Item::Image { width, height, .. } => Some((*width, *height)),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(image, mask_size, "both colour and mask grids must survive");
                assert_eq!(
                    info.image_bytes,
                    mask_size.0 as usize * mask_size.1 as usize * 4
                );
                let engine = PdfSceneEngine::new();
                let oracle = MupdfEngine::new(1);
                let (doc, _) = engine.open(&file.0, None).unwrap();
                let (reference, _) = oracle.open(&file.0, None).unwrap();
                for scale in [1.0, 2.0] {
                    let a = engine.render(doc, request(scale, None)).unwrap().unwrap();
                    let b = oracle
                        .render(reference, request(scale, None))
                        .unwrap()
                        .unwrap();
                    assert_eq!((a.width, a.height), (b.width, b.height));
                    if mask_size == (96, 72) {
                        compare(&a.bgra, &b.bgra, "fully fine alpha");
                    }
                    compare_interiors(&a.bgra, &b.bgra, a.width, mask_size, scale);
                }
                engine.close(doc);
                oracle.close(reference);
            }
        }
    }
}

#[test]
fn opaque_fine_mask_does_not_multiply_fractional_image_edge_coverage() {
    let bytes = fixture(true, (96, 72), false, true, true);
    let control = fixture(true, (0, 0), false, true, true);
    let file = TestPdf::new(&bytes);
    let control_file = TestPdf::new(&control);
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&file.0, None).unwrap();
    let (control_doc, _) = engine.open(&control_file.0, None).unwrap();
    let a = engine.render(doc, request(1.0, None)).unwrap().unwrap();
    let b = engine
        .render(control_doc, request(1.0, None))
        .unwrap()
        .unwrap();
    assert_eq!(
        a.bgra, b.bgra,
        "opaque fine mask must equal unmasked control at every edge pixel"
    );
    engine.close(doc);
    engine.close(control_doc);
}

#[test]
fn fine_alpha_area_tiles_keep_the_whole_page_sampling_grid() {
    let bytes = fixture(true, (96, 72), false, false, false);
    let file = TestPdf::new(&bytes);
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&file.0, None).unwrap();
    for scaling in [ImageScaling::Bilinear, ImageScaling::Area] {
        engine.set_image_render_settings(ImageRenderSettings {
            decode: ImageDecodeQuality::Full,
            scaling,
        });
        let scale = 0.625;
        let whole = engine.render(doc, request(scale, None)).unwrap().unwrap();
        let tile = TilePx {
            x: 9,
            y: 7,
            w: 43,
            h: 39,
        };
        let part = engine
            .render(doc, request(scale, Some(tile)))
            .unwrap()
            .unwrap();
        for y in 0..tile.h {
            let p = (((y + tile.y) * whole.width + tile.x) * 4) as usize;
            let t = (y * part.width * 4) as usize;
            // vello_cpu uses slightly different f32 rounding at a translated
            // tile origin. Keep a per-channel 1/255 gate, not a page mean.
            assert!(
                part.bgra[t..t + tile.w as usize * 4]
                    .iter()
                    .zip(&whole.bgra[p..p + tile.w as usize * 4])
                    .all(|(a, b)| a.abs_diff(*b) <= 1),
                "{scaling:?} row {y}"
            );
        }
    }
    engine.close(doc);
}

#[test]
fn oversized_crossing_planes_fail_before_allocation_and_mark_page_unsupported() {
    let bytes = fixture_grids(
        false,
        (65535, 1),
        (1, 65535),
        false,
        false,
        "q 96 0 0 72 16 14 cm /Im Do Q",
    );
    let pdf = Pdf::new(bytes.clone()).unwrap();
    let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 1);
    assert_eq!(info.image_bytes, 0);
    assert_eq!(
        info.diagnostics.fallback_reason(),
        Some("image decode failure")
    );
    let file = TestPdf::new(&bytes);
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&file.0, None).unwrap();
    assert!(engine.render(doc, request(1.0, None)).is_err());
    assert_eq!(engine.fallback_reason(doc, 0), Some("image decode failure"));
    engine.close(doc);
}

#[test]
fn gpu_fine_mask_matches_cpu_and_oracle_and_tiles_keep_exact_grid() {
    use kitab_render_cpu::native::{SceneOptions, render_scene};
    use kitab_render_gpu::GpuRenderer;
    let mut gpu = GpuRenderer::new().unwrap();
    for rgb in [false, true] {
        let bytes = fixture(rgb, (96, 72), true, false, false);
        let file = TestPdf::new(&bytes);
        let pdf = Pdf::new(bytes).unwrap();
        let scene = compile_page_at(&pdf, 0, 2.0).unwrap().0;
        let oracle = MupdfEngine::new(1);
        let (doc, _) = oracle.open(&file.0, None).unwrap();
        let image = gpu.render_page(&scene, 1.0).unwrap();
        let whole = gpu.read_pixels(&image).unwrap();
        let mut bgra = whole.clone();
        for p in bgra.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        let reference = oracle.render(doc, request(1.0, None)).unwrap().unwrap();
        compare(&bgra, &reference.bgra, "GPU vs independent MuPDF");
        let cpu = render_scene(&scene, &SceneOptions::default());
        compare(&whole, cpu.data_as_u8_slice(), "GPU vs CPU");
        let tile = gpu
            .render_tile(&scene, 1.0, (17, 13), (70, 64), None)
            .unwrap();
        let pixels = gpu.read_pixels(&tile).unwrap();
        for y in 0..tile.height {
            let a = (y * tile.width * 4) as usize;
            let b = (((y + 13) * image.width + 17) * 4) as usize;
            assert_eq!(
                &pixels[a..a + tile.width as usize * 4],
                &whole[b..b + tile.width as usize * 4]
            );
        }
        gpu.release_textures();
        oracle.close(doc);
    }
}
