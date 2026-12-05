//! Independent PDF oracle for the GPU's reordered soft-mask composition.
#![cfg(windows)]
use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_render_gpu::GpuRenderer;
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

fn stream(dictionary: &str, content: &str) -> Vec<u8> {
    format!(
        "<< {dictionary} /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
    .into_bytes()
}
fn fixture(
    kind: &str,
    masked_content: &str,
    mask_content: &str,
    backdrop: &str,
    control: bool,
) -> Vec<u8> {
    let color_space = if kind == "Alpha" {
        "DeviceRGB"
    } else {
        "DeviceGray"
    };
    let resources = format!(
        "<< /Font << /F1 5 0 R >> /XObject << /Group 7 0 R >> /ExtGState << /Mask << /SMask << /S /{kind} /G 6 0 R {backdrop} >> >> /Half << /ca 0.5 /CA 0.5 >> >> >>"
    );
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 96 80] /Resources {resources} /Contents 4 0 R >>").into_bytes(),
        stream("", &if control {
            format!("1 g 0 0 96 80 re f {}", masked_content.replace("0.75 0.25 0.1 rg", "0 g"))
        } else {
            format!("0.2 0.35 0.65 rg 0 0 96 80 re f /Mask gs {masked_content}")
        }),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        stream(&format!("/Type /XObject /Subtype /Form /BBox [16 12 80 68] /Group << /S /Transparency /I true /CS /{color_space} >> /Resources << /ExtGState << /Half << /ca 0.5 >> >> >>"), mask_content),
        stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 96 80] /Group << /S /Transparency /I true /CS /DeviceRGB >> /Resources {resources}"), "0.75 0.25 0.1 rg 10 16 46 48 re f 34 16 46 48 re f"),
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
struct TestPdf(PathBuf);
impl TestPdf {
    fn new(bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "kitab-gpu-mask-oracle-{}-{}.pdf",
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
fn assert_pixels(actual: &[u8], reference: &[u8], name: &str, is_text: bool) {
    assert_eq!(actual.len(), reference.len());
    let mut sum = 0_u64;
    let mut over8 = 0_usize;
    for (a, b) in actual.chunks_exact(4).zip(reference.chunks_exact(4)) {
        let gpu_bgra = [a[2], a[1], a[0], a[3]];
        let diffs = gpu_bgra
            .iter()
            .zip(b)
            .map(|(a, b)| a.abs_diff(*b))
            .collect::<Vec<_>>();
        sum += diffs.iter().map(|d| u64::from(*d)).sum::<u64>();
        over8 += usize::from(diffs.iter().any(|d| *d > 8));
    }
    let pixels = actual.len() / 4;
    let mean = sum as f64 / actual.len() as f64;
    let fraction = over8 as f64 / pixels as f64;
    // Font substitution/rasterization can move an antialiased edge. Text
    // additionally checks every shared opaque interior against the independent
    // unmasked controls below; geometry cases keep the strict whole-page gate.
    let (max_mean, max_fraction) = if is_text { (1.2, 1.0) } else { (0.65, 0.005) };
    assert!(
        mean < max_mean && fraction < max_fraction,
        "{name}: mean={mean:.4}, over8={:.3}%",
        fraction * 100.0
    );
}

fn assert_text_interiors(
    actual: &[u8],
    reference: &[u8],
    control_gpu: &[u8],
    control_oracle: &[u8],
    width: usize,
    name: &str,
) {
    let height = actual.len() / 4 / width;
    let mut checked = 0;
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let solid = (y - 1..=y + 1).all(|sy| {
                (x - 1..=x + 1).all(|sx| {
                    let at = (sy * width + sx) * 4;
                    control_gpu[at..at + 3].iter().all(|v| *v <= 3)
                        && control_oracle[at..at + 3].iter().all(|v| *v <= 3)
                })
            });
            if solid {
                let at = (y * width + x) * 4;
                let gpu_bgra = [actual[at + 2], actual[at + 1], actual[at], actual[at + 3]];
                assert!(
                    gpu_bgra
                        .iter()
                        .zip(&reference[at..at + 4])
                        .all(|(a, b)| a.abs_diff(*b) <= 6),
                    "{name} solid ({x},{y}): GPU {gpu_bgra:?}, oracle {:?}",
                    &reference[at..at + 4]
                );
                checked += 1;
            }
        }
    }
    assert!(
        checked >= 50,
        "{name}: only {checked} common glyph interior pixels"
    );
}

#[test]
fn alpha_and_luminosity_pdf_masks_match_mupdf_for_paths_groups_and_text() {
    let mut gpu = GpuRenderer::new().expect("Direct3D 12 adapter");
    for (kind, mask_content, backdrop) in [
        ("Luminosity", "0.5 g 16 12 64 56 re f", ""),
        ("Luminosity", "0.5 g 24 20 40 40 re f", "/BC [0.25]"),
        (
            "Alpha",
            "/Half gs 1 0 0 rg 16 12 40 56 re f 40 12 40 56 re f",
            "",
        ),
    ] {
        for (case, content, is_text) in [
            (
                "paths",
                "0.75 0.25 0.1 rg 10 16 46 48 re f 34 16 46 48 re f",
                false,
            ),
            ("group", "/Half gs /Group Do", false),
            (
                "text",
                "0.75 0.25 0.1 rg BT /F1 52 Tf 8 20 Td [(H) 600 (H)] TJ ET",
                true,
            ),
        ] {
            let bytes = fixture(kind, content, mask_content, backdrop, false);
            let file = TestPdf::new(&bytes);
            let pdf = Pdf::new(bytes).unwrap();
            let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
            assert_eq!(skipped, 0, "{kind}/{case}");
            assert_eq!(info.diagnostics.fallback_reason(), None, "{kind}/{case}");
            let oracle = MupdfEngine::new(1);
            let (doc, _) = oracle.open(&file.0, None).unwrap();
            let control = is_text.then(|| {
                let bytes = fixture(kind, content, mask_content, backdrop, true);
                let file = TestPdf::new(&bytes);
                let pdf = Pdf::new(bytes).unwrap();
                let scene = compile_page_at(&pdf, 0, 2.0).unwrap().0;
                let (doc, _) = oracle.open(&file.0, None).unwrap();
                (file, scene, doc)
            });
            for scale in [1.0, 2.0] {
                let request = RenderRequest {
                    page: 0,
                    scale,
                    rotation: 0,
                    tile: None,
                    generation: 0,
                };
                let reference = oracle.render(doc, request).unwrap().unwrap();
                let image = gpu
                    .render_page(&scene, f64::from(scale))
                    .expect("the fixture must actually use the GPU");
                let pixels = gpu.read_pixels(&image).unwrap();
                assert_eq!(
                    (image.width, image.height),
                    (reference.width, reference.height)
                );
                assert_pixels(
                    &pixels,
                    &reference.bgra,
                    &format!("{kind}/{case}/{backdrop}/{scale}"),
                    is_text,
                );
                if let Some((_, control_scene, control_doc)) = &control {
                    let control_reference = oracle.render(*control_doc, request).unwrap().unwrap();
                    let control_image = gpu.render_page(control_scene, f64::from(scale)).unwrap();
                    let control_pixels = gpu.read_pixels(&control_image).unwrap();
                    assert_text_interiors(
                        &pixels,
                        &reference.bgra,
                        &control_pixels,
                        &control_reference.bgra,
                        image.width as usize,
                        &format!("{kind}/{case}/{backdrop}/{scale}"),
                    );
                }
                gpu.release_textures();
            }
            if let Some((_, _, control_doc)) = control {
                oracle.close(control_doc);
            }
            oracle.close(doc);
        }
    }
}
