//! Independent PDF blend oracle: bypass routing and display contrast on the native side.
use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::{device::compile_page_at, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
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

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}

fn fixture(mode: &str, content: &str, group: &str, group_options: &str) -> Vec<u8> {
    let resources = format!(
        "<< /ExtGState << /B << /BM /{mode} >> \
        /Half << /ca 0.5 /CA 0.5 >> \
        /Mask << /SMask << /S /Luminosity /G 6 0 R >> >> \
        /AlphaMask << /SMask << /S /Alpha /G 6 0 R >> >> >> \
        /Font << /F 8 0 R >> /XObject << /Group 5 0 R /Image 7 0 R >> >>"
    );
    let objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 96 80] /Resources {resources} /Contents 4 0 R >>").into_bytes(),
        stream("", format!("0.65 0.3 0.8 rg 0 0 96 80 re f {content}").as_bytes()),
        stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 96 80] \
            /Group << /S /Transparency {group_options} >> /Resources {resources}"), group.as_bytes()),
        stream("/Type /XObject /Subtype /Form /BBox [0 0 96 80] \
            /Group << /S /Transparency /I true /CS /DeviceRGB >> /Resources << >>", 
            b"0.5 g 0 0 96 80 re f"),
        stream("/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8", &[51, 179, 102]),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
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

fn compare(mode: &str, case: &str, content: &str, group: &str) {
    compare_group(mode, case, content, group, "/I true /CS /DeviceRGB");
}

fn compare_group(mode: &str, case: &str, content: &str, group: &str, options: &str) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let bytes = fixture(mode, content, group, options);
    let pdf = Pdf::new(bytes.clone()).unwrap();
    let (scene, skipped, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
    assert_eq!(skipped, 0, "{mode}/{case}");
    assert_eq!(info.diagnostics.fallback_reason(), None, "{mode}/{case}");
    let path = std::env::temp_dir().join(format!(
        "kitab-blend-oracle-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    let engine = MupdfEngine::new(1);
    let (document, _) = engine.open(&path, None).unwrap();
    let oracle = engine
        .render(
            document,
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
    engine.close(document);
    // MuPDF's close is queued to its worker, which still owns the file handle
    // for a moment; Windows refuses to delete it until that job has run.
    remove_when_released(&path);
    let native = render_scene(&scene, &SceneOptions::default());
    let rgba = native.data_as_u8_slice();
    assert_eq!((oracle.width, oracle.height), (96, 80));
    // Rectangles have integer edges; samples cover foreground, background and overlap.
    for (x, y) in [(30usize, 40usize), (48, 40), (60, 40), (4, 4), (90, 70)] {
        let offset = (y * 96 + x) * 4;
        let reference = &oracle.bgra[offset..offset + 4];
        let actual = &rgba[offset..offset + 4];
        for (a, b) in actual
            .iter()
            .zip([reference[2], reference[1], reference[0], reference[3]])
        {
            // MuPDF quantises the 8-bit blend pipeline slightly differently from
            // vello; the largest observed delta is 6 (ColorDodge with ca 0.5).
            assert!(
                a.abs_diff(b) <= 8,
                "{mode}/{case} ({x},{y}): native {actual:?}, MuPDF BGRA {reference:?}"
            );
        }
    }
    let tile = render_scene_region(&scene, &SceneOptions::default(), (20.0, 20.0, 76.0, 60.0));
    let tile_bytes = tile.data_as_u8_slice();
    let mut differing = Vec::new();
    for y in 0..40 {
        for x in 0..56 {
            let at = (y * 56 + x) * 4;
            let full = ((y + 20) * 96 + x + 20) * 4;
            // Layer edges round in 8-bit chunks; `native_tiles` accepts the same
            // two-level tolerance between a tile and the full-page render.
            if tile_bytes[at..at + 4]
                .iter()
                .zip(&rgba[full..full + 4])
                .any(|(tile, page)| tile.abs_diff(*page) > 2)
            {
                differing.push((
                    x,
                    y,
                    tile_bytes[at..at + 4].to_vec(),
                    rgba[full..full + 4].to_vec(),
                ));
            }
        }
    }
    assert!(
        differing.is_empty(),
        "{mode}/{case} tile differs at {} pixels: {:?}",
        differing.len(),
        &differing[..differing.len().min(12)]
    );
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
fn all_pdf_blends_match_mupdf_on_paths_alpha_images_and_isolated_groups() {
    for mode in MODES {
        for (case, content, group) in [
            ("path", "/B gs 0.2 0.7 0.4 rg 20 20 56 40 re f", ""),
            (
                "alpha",
                "/B gs /Half gs 0.2 0.7 0.4 rg 20 20 56 40 re f",
                "",
            ),
            (
                "image",
                "/B gs /Half gs q 56 0 0 40 20 20 cm /Image Do Q",
                "",
            ),
            (
                "group",
                "/B gs /Half gs /Group Do",
                "0.2 0.7 0.4 rg 20 20 40 40 re f 40 20 36 40 re f",
            ),
            ("mask", "/B gs /Mask gs 0.2 0.7 0.4 rg 20 20 56 40 re f", ""),
            (
                "group-mask",
                "/B gs /Half gs /Mask gs /Group Do",
                "0.2 0.7 0.4 rg 20 20 40 40 re f 40 20 36 40 re f",
            ),
            ("stroke", "/B gs 0.2 0.7 0.4 RG 20 w 20 40 m 76 40 l S", ""),
            (
                "alpha-mask",
                "/B gs /AlphaMask gs 0.2 0.7 0.4 rg 20 20 56 40 re f",
                "",
            ),
            ("black", "/B gs 0 g 20 20 56 40 re f", ""),
            ("white", "/B gs 1 g 20 20 56 40 re f", ""),
        ] {
            compare(mode, case, content, group);
        }
    }
}

#[test]
fn isolated_alpha_one_group_gives_children_a_transparent_backdrop() {
    for mode in MODES {
        compare(
            mode,
            "inner-blend",
            "/Group Do",
            "/B gs 0.2 0.7 0.4 rg 20 20 56 40 re f",
        );
    }
}

#[test]
fn normal_children_in_nonisolated_groups_keep_group_opacity_and_masks() {
    for mode in MODES {
        for options in ["/CS /DeviceRGB", "/I false /CS /DeviceRGB"] {
            for (case, content) in [
                ("nonisolated-half", "/B gs /Half gs /Group Do"),
                ("nonisolated-mask", "/B gs /Half gs /Mask gs /Group Do"),
            ] {
                compare_group(
                    mode,
                    case,
                    content,
                    "0.2 0.7 0.4 rg 20 20 40 40 re f 40 20 36 40 re f",
                    options,
                );
            }
        }
    }
}

#[test]
fn unsafe_group_features_are_explicitly_routed_to_independent_rendering() {
    for (options, group) in [
        (
            "/I false /CS /DeviceRGB",
            "/B gs 0.2 0.7 0.4 rg 20 20 56 40 re f",
        ),
        ("/I true /K true /CS /DeviceRGB", "0 g 20 20 56 40 re f"),
        ("/I true /CS /DeviceCMYK", "0 g 20 20 56 40 re f"),
    ] {
        let pdf = Pdf::new(fixture("Multiply", "/Half gs /Group Do", group, options)).unwrap();
        let (_, _, info) = compile_page_at(&pdf, 0, 2.0).unwrap();
        assert_eq!(
            info.diagnostics.fallback_reason(),
            Some("unsupported PDF compositing")
        );
    }
}
