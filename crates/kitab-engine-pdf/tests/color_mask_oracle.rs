//! Product-routing oracle for soft-mask color conversion.
//!
//! A colored luminosity mask must not use the sRGB luminance shader: PDF
//! converts through the mask's blending color space, and the shader path is
//! measurably wrong (pure red differs from the independent MuPDF render by 25
//! levels). Those pages route to the independent engine. Grayscale luminosity
//! and all alpha masks stay on the native path.
//!
//! The fixtures contain solid paths only, so font rasterization cannot affect
//! the comparison.

use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{Rect, Shape};
use kitab_pdf_scene::{Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_ui::engine::DocEngine;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

fn stream(dictionary: &str, content: &str) -> Vec<u8> {
    format!(
        "<< {dictionary} /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
    .into_bytes()
}

#[derive(Clone)]
struct Case {
    name: &'static str,
    kind: &'static str,
    /// Blending color space of the mask's own transparency group.
    mask_cs: &'static str,
    /// Mask drawing operations.
    content: &'static str,
    /// Mask resources (nested soft mask or nothing).
    resources: &'static str,
    backdrop: &'static str,
    invert: bool,
    /// Colored luminosity needs the independent engine.
    colored: bool,
    /// The native shader path is measurably wrong for this fixture.
    native_error: bool,
    /// The GPU encoder accepts this mask (non-identity transfer functions do not).
    gpu_ok: bool,
    /// Extra objects after the six standard ones, as complete object bodies.
    extra: Vec<Vec<u8>>,
}

fn plain(
    name: &'static str,
    kind: &'static str,
    mask_cs: &'static str,
    content: &'static str,
    backdrop: &'static str,
    invert: bool,
    colored: bool,
) -> Case {
    Case {
        name,
        kind,
        mask_cs,
        content,
        resources: "",
        backdrop,
        invert,
        colored,
        native_error: true,
        gpu_ok: !invert,
        extra: Vec::new(),
    }
}

fn cases() -> Vec<Case> {
    let cases = vec![
        // The known color-conversion gap: must route away from the shader path.
        plain(
            "lum/red/opaque",
            "Luminosity",
            "DeviceRGB",
            "1 0 0 rg 0 0 32 32 re f",
            "",
            false,
            true,
        ),
        plain(
            "lum/green/opaque",
            "Luminosity",
            "DeviceRGB",
            "0 1 0 rg 0 0 32 32 re f",
            "",
            false,
            true,
        ),
        // Pure blue happens to be close under both luminance definitions, so it
        // still checks that colored masks route away without proving a gap.
        Case {
            native_error: false,
            ..plain(
                "lum/blue/opaque",
                "Luminosity",
                "DeviceRGB",
                "0 0 1 rg 0 0 32 32 re f",
                "",
                false,
                true,
            )
        },
        plain(
            "lum/red/backdrop",
            "Luminosity",
            "DeviceRGB",
            "",
            "/BC [1 0 0]",
            false,
            true,
        ),
        // A gray group does not make colored paint gray.
        plain(
            "lum/gray-group/red-paint",
            "Luminosity",
            "DeviceGray",
            "1 0 0 rg 0 0 32 32 re f",
            "",
            false,
            true,
        ),
        // A colored nested mask changes the outer alpha mask's coverage too.
        Case {
            name: "alpha/colored-nested-lum",
            kind: "Alpha",
            mask_cs: "DeviceRGB",
            content: "/Inner gs 0.9 g 0 0 32 32 re f",
            resources: "/ExtGState << /Inner << /SMask << /S /Luminosity /G 7 0 R >> >> >>",
            backdrop: "",
            invert: false,
            colored: true,
            native_error: true,
            gpu_ok: true,
            extra: vec![stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 32 32] \
                     /Group << /S /Transparency /I true /CS /DeviceRGB >>",
                "1 0 0 rg 0 0 32 32 re f",
            )],
        },
        // The supported set: grayscale luminosity and every alpha mask.
        plain(
            "lum/gray/opaque",
            "Luminosity",
            "DeviceGray",
            "0.25 g 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        plain(
            "lum/gray/half",
            "Luminosity",
            "DeviceGray",
            "/Half gs 0.25 g 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        plain(
            "lum/gray/invert",
            "Luminosity",
            "DeviceGray",
            "/Half gs 0.25 g 0 0 32 32 re f",
            "",
            true,
            false,
        ),
        plain(
            "lum/gray/backdrop",
            "Luminosity",
            "DeviceGray",
            "",
            "/BC [0.25]",
            false,
            false,
        ),
        // A gray RGB group is still grayscale coverage.
        plain(
            "lum/rgb-group/gray-paint",
            "Luminosity",
            "DeviceRGB",
            "0.5 g 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        plain(
            "alpha/red/opaque",
            "Alpha",
            "DeviceRGB",
            "1 0 0 rg 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        plain(
            "alpha/green/half",
            "Alpha",
            "DeviceRGB",
            "/Half gs 0 1 0 rg 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        plain(
            "alpha/blue/opaque",
            "Alpha",
            "DeviceRGB",
            "0 0 1 rg 0 0 32 32 re f",
            "",
            false,
            false,
        ),
        // An alpha mask ignores /BC entirely.
        plain(
            "alpha/backdrop-ignored",
            "Alpha",
            "DeviceRGB",
            "",
            "/BC [1 0 0]",
            false,
            false,
        ),
    ];
    cases
}

fn fixture(case: &Case) -> Vec<u8> {
    let transfer = if case.invert { "/TR 6 0 R" } else { "" };
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 32 32] \
             /Resources << /ExtGState << /M << /SMask << /S /{} /G 5 0 R {} {transfer} >> >> >> >> \
             /Contents 4 0 R >>",
            case.kind, case.backdrop,
        )
        .into_bytes(),
        stream("", "1 g 0 0 32 32 re f /M gs 0 g 0 0 32 32 re f"),
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 32 32] \
                 /Group << /S /Transparency /I true /CS /{} >> \
                 /Resources << /ExtGState << /Half << /ca 0.5 /CA 0.5 >> >> {} >>",
                case.mask_cs, case.resources,
            ),
            case.content,
        ),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec(),
    ];
    objects.extend(case.extra.iter().cloned());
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

fn request() -> RenderRequest {
    RenderRequest {
        page: 0,
        scale: 1.0,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

fn remove_when_released(path: &Path) {
    for _ in 0..200 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    std::fs::remove_file(path).unwrap();
}

fn max_difference(left: &[u8], right: &[u8]) -> (u8, usize) {
    assert_eq!(
        left.len(),
        right.len(),
        "both renders must cover the same page"
    );
    let mut worst = (0, 0);
    for (index, (left, right)) in left.iter().zip(right).enumerate() {
        let difference = left.abs_diff(*right);
        if difference > worst.0 {
            worst = (difference, index);
        }
    }
    worst
}

fn window(pixels: &[u8], index: usize) -> &[u8] {
    &pixels[index.saturating_sub(3)..(index + 4).min(pixels.len())]
}

#[test]
fn colored_luminosity_masks_route_to_the_independent_engine() {
    let number = AtomicU64::new(0);
    for case in cases().into_iter().filter(|case| case.colored) {
        let bytes = fixture(&case);
        let pdf = Pdf::new(bytes.clone()).unwrap();
        let (scene, _skipped, info) = compile_page_at(&pdf, 0, 1.0).unwrap();
        assert!(
            info.diagnostics.fallback_reason().is_some(),
            "{} must be diagnosed before caching",
            case.name
        );
        assert!(
            info.diagnostics.unsupported_compositing != 0,
            "{} must count the unsupported compositing",
            case.name
        );

        let path = std::env::temp_dir().join(format!(
            "kitab-color-mask-route-{}-{}.pdf",
            std::process::id(),
            number.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, &bytes).unwrap();
        let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
        let (doc, _) = routed.open(&path, None).unwrap();
        let product = routed.render(doc, request()).unwrap().unwrap();
        routed.close(doc);

        let reference = MupdfEngine::new(1);
        let (doc, _) = reference.open(&path, None).unwrap();
        let expected = reference.render(doc, request()).unwrap().unwrap();
        reference.close(doc);
        remove_when_released(&path);

        let (difference, index) = max_difference(&product.bgra, &expected.bgra);
        assert!(
            difference <= 2,
            "{}: routed page differs from the independent oracle by {difference} levels at \
             byte {index}: product {:?}, oracle {:?}",
            case.name,
            window(&product.bgra, index),
            window(&expected.bgra, index)
        );
        // Prove the native shader path really is the one that was rejected.
        let native = render_scene(&scene, &SceneOptions::default());
        let (native_difference, _) = max_difference(native.data_as_u8_slice(), &expected.bgra);
        if case.native_error {
            assert!(
                native_difference > 8,
                "{}: the native path was expected to be wrong ({native_difference} levels), \
                 so this fixture no longer covers the color conversion",
                case.name
            );
        }
    }
}

#[test]
fn gray_luminosity_and_alpha_masks_stay_native_and_match_mupdf() {
    let number = AtomicU64::new(0);
    for case in cases().into_iter().filter(|case| !case.colored) {
        let bytes = fixture(&case);
        let pdf = Pdf::new(bytes.clone()).unwrap();
        let (scene, _skipped, info) = compile_page_at(&pdf, 0, 1.0).unwrap();
        // A `Some` reason is exactly what sends the page to the independent
        // engine, so this proves the supported set still renders natively.
        assert_eq!(
            info.diagnostics.fallback_reason(),
            None,
            "{} must not need the fallback",
            case.name
        );

        let path = std::env::temp_dir().join(format!(
            "kitab-color-mask-native-{}-{}.pdf",
            std::process::id(),
            number.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, &bytes).unwrap();
        let reference = MupdfEngine::new(1);
        let (doc, _) = reference.open(&path, None).unwrap();
        let expected = reference.render(doc, request()).unwrap().unwrap();
        reference.close(doc);
        remove_when_released(&path);

        // Compare the scene renderers, not the window engine: the engine
        // deliberately applies the D31 text-contrast curve to page bitmaps,
        // which would hide or fake a mask error.
        let native = render_scene(&scene, &SceneOptions::default());
        let (difference, index) = max_difference(native.data_as_u8_slice(), &expected.bgra);
        assert!(
            difference <= 3,
            "{}: native scene differs from MuPDF by {difference} levels at byte {index}: \
             native {:?}, oracle {:?}",
            case.name,
            window(native.data_as_u8_slice(), index),
            window(&expected.bgra, index)
        );
        let mut gpu = kitab_render_gpu::GpuRenderer::new().expect("Direct3D 12 adapter");
        if case.gpu_ok {
            let image = gpu.render_page(&scene, 1.0).unwrap();
            let pixels = gpu.read_pixels(&image).unwrap();
            gpu.release_textures();
            let (difference, index) = max_difference(&pixels, &expected.bgra);
            assert!(
                difference <= 3,
                "{}: GPU scene differs from MuPDF by {difference} levels at byte {index}: \
                 GPU {:?}, oracle {:?}",
                case.name,
                window(&pixels, index),
                window(&expected.bgra, index)
            );
        } else {
            // Only a non-identity transfer function may keep a gray mask on the CPU.
            assert!(matches!(
                kitab_render_gpu::scene::to_vello(&scene, 1.0),
                Err(kitab_render_gpu::scene::Unsupported::SoftMask)
            ));
        }
    }
}

#[test]
fn alpha_masks_ignore_luminosity_backdrops_before_applying_transfer() {
    for half in [false, true] {
        for invert in [false, true] {
            let render = |background| {
                let mask = MaskScene {
                    kind: MaskKind::Alpha,
                    background,
                    transfer: invert
                        .then(|| Box::new(std::array::from_fn(|value| 255 - value as u8))),
                    items: if half {
                        vec![Item::Fill {
                            path: Rect::new(0.0, 0.0, 32.0, 32.0).to_path(0.01),
                            paint: Paint::Solid(Color::from_rgba8(255, 0, 0, 128)),
                            rule: FillRule::NonZero,
                        }]
                    } else {
                        Vec::new()
                    },
                };
                render_scene(
                    &PageScene {
                        width: 32.0,
                        height: 32.0,
                        items: vec![
                            Item::PushMask(Box::new(mask)),
                            Item::Fill {
                                path: Rect::new(0.0, 0.0, 32.0, 32.0).to_path(0.01),
                                paint: Paint::Solid(Color::BLACK),
                                rule: FillRule::NonZero,
                            },
                            Item::PopMask,
                        ],
                    },
                    &SceneOptions::default(),
                )
            };
            let reference = render(None);
            let with_backdrop = render(Some(Color::from_rgba8(255, 255, 255, 255)));
            assert_eq!(
                with_backdrop.data_as_u8_slice(),
                reference.data_as_u8_slice(),
                "half={half}, invert={invert}"
            );
            if !half {
                let expected = if invert { 0 } else { 255 };
                assert_eq!(
                    &reference.data_as_u8_slice()[(16 * 32 + 16) * 4..][..4],
                    &[expected, expected, expected, 255]
                );
            }
        }
    }
}
