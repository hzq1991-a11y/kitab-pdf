//! D48: independent MuPDF checks for masked text and bounded Type3 blending.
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
fn fixture(mode: &str, text: &str, mask: &str, charproc: Option<&str>, control: bool) -> Vec<u8> {
    let text = if control {
        text.replace("/Half gs", "").replace("/Unequal gs", "")
    } else {
        text.to_string()
    };
    let background = if control { "1 g" } else { "0.65 0.3 0.8 rg" };
    let paint = if control {
        "0 g 0 G"
    } else {
        "0.2 0.7 0.4 rg 0.2 0.7 0.4 RG"
    };
    let state = if control {
        "".to_string()
    } else {
        format!("/B gs {}", if mask.is_empty() { "" } else { "/M gs" })
    };
    let resources = format!(
        "<< /Font << /F 5 0 R >> /ExtGState << /Half << /ca 0.5 /CA 0.5 >> /Unequal << /ca 0.35 /CA 0.7 >> /B << /BM /{mode} >> /M << /SMask << /S /{} /G 6 0 R >> >> >> >>",
        if mask.is_empty() { "Luminosity" } else { mask }
    );
    let font = if charproc.is_some() {
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 700 700] /FontMatrix [.001 0 0 .001 0 0] /FirstChar 72 /LastChar 72 /Widths [722] /Encoding << /Type /Encoding /Differences [72 /H] >> /CharProcs << /H 7 0 R >> /Resources << /ExtGState << /Local << /BM /Screen >> /Reset << /BM /Normal >> /Fade << /ca 0.5 /CA 0.5 >> /InnerMask << /SMask << /S /Luminosity /G 6 0 R >> >> >> >> >>".to_vec()
    } else {
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 72 /LastChar 72 /Widths [722] >>".to_vec()
    };
    let mask_content = if mask == "Alpha" {
        "/A gs 0 0 120 100 re f"
    } else {
        "0.5 g 0 0 120 100 re f"
    };
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 120 100] /Resources {resources} /Contents 4 0 R >>").into_bytes(),
        stream("", &format!("{background} 0 0 120 100 re f {state} {paint} 4 w {text}")),
        font,
        stream("/Type /XObject /Subtype /Form /BBox [0 0 120 100] /Group << /S /Transparency /I true /CS /DeviceRGB >> /Resources << /ExtGState << /A << /ca 0.5 >> >> >>", mask_content),
        stream("", charproc.unwrap_or("")),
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
fn native(bytes: &[u8]) -> Vec<u8> {
    let pdf = Pdf::new(bytes.to_vec()).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0, "{:?}", info.diagnostics);
    assert_eq!(info.diagnostics.fallback_reason(), None);
    render_scene(&scene, &SceneOptions::default())
        .data_as_u8_slice()
        .to_vec()
}
fn mupdf(bytes: &[u8]) -> Vec<u8> {
    engine_pixels(bytes, &MupdfEngine::new(1))
}
fn engine_pixels(bytes: &[u8], engine: &impl DocEngine) -> Vec<u8> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kitab-text-blend-d48-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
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
    for _ in 0..200 {
        match std::fs::remove_file(&path) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    assert!(!path.exists(), "MuPDF did not release fixture");
    assert_eq!((result.width, result.height), (120, 100));
    let mut rgba = result.bgra;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    rgba
}
fn compare(text: &str, mask: &str, charproc: Option<&str>) {
    compare_using(text, mask, charproc, native);
}
fn compare_using(
    text: &str,
    mask: &str,
    charproc: Option<&str>,
    render: impl FnMut(&[u8]) -> Vec<u8>,
) {
    compare_modes(text, mask, charproc, &MODES, render);
}
fn compare_modes(
    text: &str,
    mask: &str,
    charproc: Option<&str>,
    modes: &[&str],
    mut render: impl FnMut(&[u8]) -> Vec<u8>,
) {
    let control = fixture("Normal", text, "", charproc, true);
    let controls = [render(&control), mupdf(&control)];
    let mut interiors = Vec::new();
    for y in 1..99 {
        for x in 1..119 {
            if controls.iter().all(|p| {
                (y - 1..=y + 1).all(|yy| {
                    (x - 1..=x + 1).all(|xx| {
                        p[(yy * 120 + xx) * 4..(yy * 120 + xx) * 4 + 3]
                            .iter()
                            .all(|v| *v <= 2)
                    })
                })
            }) {
                interiors.push((y * 120 + x) * 4);
            }
        }
    }
    assert!(interiors.len() > 40, "fixture needs shared interiors");
    for &mode in modes {
        let bytes = fixture(mode, text, mask, charproc, false);
        let actual = render(&bytes);
        let reference = mupdf(&bytes);
        for &offset in &interiors {
            for channel in 0..4 {
                assert!(
                    actual[offset + channel].abs_diff(reference[offset + channel]) <= 5,
                    "{mode}/{mask}/{text}/{charproc:?} at {offset}: native {:?}, MuPDF {:?}",
                    &actual[offset..offset + 4],
                    &reference[offset..offset + 4]
                );
            }
        }
    }
}
#[test]
fn masked_outline_text_matches_mupdf() {
    for mask in ["Luminosity", "Alpha"] {
        for text in [
            "BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET",
            "BT /F 64 Tf 2 Tr 20 20 Td (H) Tj ET",
            "BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET",
        ] {
            compare(text, mask, None);
        }
    }
}
#[test]
fn single_path_type3_outer_blend_matches_mupdf() {
    for charproc in [
        "722 0 d0 0 0 600 600 re f",
        "722 0 0 0 600 600 d1 0 0 600 600 re f",
        "722 0 d0 150 w 100 100 400 400 re S",
    ] {
        for mask in ["", "Luminosity", "Alpha"] {
            for text in ["BT /F 64 Tf 20 20 Td (H) Tj ET"] {
                compare(text, mask, Some(charproc));
            }
        }
    }
}
#[cfg(windows)]
#[test]
fn gpu_masked_outline_text_matches_mupdf() {
    let mut gpu = kitab_render_gpu::GpuRenderer::new().expect("Direct3D 12 adapter");
    for mask in ["Luminosity", "Alpha"] {
        for text in [
            "BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET",
            "BT /F 64 Tf 2 Tr 20 20 Td (H) Tj ET",
            "BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET",
        ] {
            compare_using(text, mask, None, |bytes| gpu_pixels(&mut gpu, bytes));
        }
    }
}
#[cfg(windows)]
fn gpu_pixels(gpu: &mut kitab_render_gpu::GpuRenderer, bytes: &[u8]) -> Vec<u8> {
    let pdf = Pdf::new(bytes.to_vec()).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(info.diagnostics.fallback_reason(), None);
    let image = gpu.render_page(&scene, 1.0).expect("fixture must use GPU");
    assert_eq!((image.width, image.height), (120, 100));
    let pixels = gpu.read_pixels(&image).unwrap();
    gpu.release_textures();
    pixels
}
#[cfg(windows)]
#[test]
fn gpu_single_path_type3_outer_blend_matches_mupdf() {
    let mut gpu = kitab_render_gpu::GpuRenderer::new().expect("Direct3D 12 adapter");
    for charproc in [
        "722 0 d0 0 0 600 600 re f",
        "722 0 0 0 600 600 d1 0 0 600 600 re f",
        "722 0 d0 150 w 100 100 400 400 re S",
    ] {
        for mask in ["", "Luminosity", "Alpha"] {
            compare_using(
                "BT /F 64 Tf 20 20 Td (H) Tj ET",
                mask,
                Some(charproc),
                |bytes| gpu_pixels(&mut gpu, bytes),
            );
        }
    }
}
#[test]
fn normal_multi_type3_and_translucent_text_match_mupdf() {
    // Adjacent glyphs render the same whether the mask is applied per show or
    // per glyph, so they stay native in every mask mode. A `d1` (colored) Type3
    // glyph is knocked out as one shape, so its overlap also stays native.
    for mask in ["", "Luminosity", "Alpha"] {
        for (text, charproc) in [
            (
                "BT /F 64 Tf 10 20 Td (HH) Tj ET",
                Some("722 0 d0 0 0 600 600 re f"),
            ),
            (
                "BT /F 64 Tf 20 20 Td [(H) 400 (H)] TJ ET",
                Some("722 0 0 0 600 600 d1 0 0 600 600 re f"),
            ),
            ("/Half gs BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET", None),
            ("/Half gs BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET", None),
        ] {
            compare_modes(text, mask, charproc, &["Normal"], native);
        }
    }
    // An uncolored (`d0`) Type3 overlap is masked per glyph by MuPDF, so it
    // only stays native without a soft mask; the masked case is asserted in
    // `overlapping_type3_and_translucent_text_route_to_mupdf`.
    compare_modes(
        "BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET",
        "",
        Some("722 0 d0 0 0 600 600 re f"),
        &["Normal"],
        native,
    );
}
#[cfg(windows)]
#[test]
fn gpu_normal_translucent_outline_matches_mupdf() {
    let mut gpu = kitab_render_gpu::GpuRenderer::new().expect("Direct3D 12 adapter");
    for mask in ["", "Luminosity", "Alpha"] {
        for text in [
            "/Half gs BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET",
            "/Half gs BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET",
        ] {
            compare_modes(text, mask, None, &["Normal"], |bytes| {
                gpu_pixels(&mut gpu, bytes)
            });
        }
    }
}
#[test]
fn overlapping_type3_and_translucent_text_route_to_mupdf() {
    use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    for mode in MODES.into_iter().filter(|mode| *mode != "Normal") {
        for mask in ["", "Luminosity", "Alpha"] {
            for (text, charproc) in [
                (
                    "BT /F 64 Tf 10 20 Td (HH) Tj ET",
                    Some("722 0 d0 0 0 600 600 re f"),
                ),
                (
                    "BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET",
                    Some("722 0 d0 0 0 600 600 re f"),
                ),
                (
                    "BT /F 64 Tf 20 20 Td [(H) 400 (H)] TJ ET",
                    Some("722 0 0 0 600 600 d1 0 0 600 600 re f"),
                ),
                ("/Half gs BT /F 64 Tf 0 Tr 20 20 Td (H) Tj ET", None),
                ("/Half gs BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET", None),
                ("/Unequal gs BT /F 64 Tf 2 Tr 20 20 Td (H) Tj ET", None),
            ] {
                let bytes = fixture(mode, text, mask, charproc, false);
                let pdf = Pdf::new(bytes.clone()).unwrap();
                let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
                assert!(skipped > 0, "{mode}/{mask}/{text}");
                assert_eq!(
                    info.diagnostics.fallback_reason(),
                    Some("unsupported PDF compositing")
                );
                assert_eq!(
                    engine_pixels(&bytes, &routed),
                    mupdf(&bytes),
                    "routed {mode}/{mask}/{text}"
                );
            }
        }
    }
    // Normal, masked uncolored Type3 overlap: MuPDF replays the CharProc per
    // glyph under the show mask, so the overlap accumulates there.
    for mask in ["Luminosity", "Alpha"] {
        let text = "BT /F 64 Tf 20 20 Td [(H) 722 (H)] TJ ET";
        let bytes = fixture(
            "Normal",
            text,
            mask,
            Some("722 0 d0 0 0 600 600 re f"),
            false,
        );
        let pdf = Pdf::new(bytes.clone()).unwrap();
        let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
        assert!(skipped > 0, "Normal/{mask}/{text}");
        assert_eq!(
            info.diagnostics.fallback_reason(),
            Some("unsupported PDF compositing")
        );
        assert_eq!(
            engine_pixels(&bytes, &routed),
            mupdf(&bytes),
            "routed Normal/{mask}/{text}"
        );
    }
    // Normal text needs the same knockout shape. A translucent Tr 2 fill/stroke
    // pair cannot be painted as two independent callbacks.
    for mask in ["", "Luminosity", "Alpha"] {
        let text = "/Unequal gs BT /F 64 Tf 2 Tr 20 20 Td (H) Tj ET";
        let bytes = fixture("Normal", text, mask, None, false);
        let pdf = Pdf::new(bytes.clone()).unwrap();
        let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
        assert!(skipped > 0, "Normal/{mask}");
        assert_eq!(
            info.diagnostics.fallback_reason(),
            Some("unsupported PDF compositing")
        );
        assert_eq!(
            engine_pixels(&bytes, &routed),
            mupdf(&bytes),
            "routed Normal/{mask}/{text}"
        );
    }
}
#[test]
fn complex_type3_blend_stays_on_fallback() {
    for charproc in [
        "722 0 d0 0 0 400 400 re f 200 200 400 400 re f",
        "722 0 d0 q /Local gs 0 0 600 600 re f Q",
        "722 0 d0 q /Reset gs 0 0 600 600 re f Q",
        "722 0 d0 q /Fade gs 0 0 600 600 re f Q",
        "722 0 d0 q /InnerMask gs 0 0 600 600 re f Q",
    ] {
        let bytes = fixture(
            "Multiply",
            "BT /F 64 Tf 20 20 Td (H) Tj ET",
            "",
            Some(charproc),
            false,
        );
        let pdf = Pdf::new(bytes).unwrap();
        let (_, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
        assert!(skipped > 0, "{charproc}");
        assert_eq!(
            info.diagnostics.fallback_reason(),
            Some("unsupported PDF compositing"),
            "{charproc}"
        );
    }
}
