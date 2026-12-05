//! D48: independent PDF oracle for the exact Vello #1198 scope boundary.
#![cfg(windows)]
use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_pdf_scene::kurbo::{Affine, Rect, Shape};
use kitab_pdf_scene::{BlendMode, Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::{GpuRenderer, scene};
use kitab_ui::engine::DocEngine;
use std::sync::atomic::{AtomicU64, Ordering};

const MODES: [(BlendMode, &str); 16] = [
    (BlendMode::Normal, "Normal"),
    (BlendMode::Multiply, "Multiply"),
    (BlendMode::Screen, "Screen"),
    (BlendMode::Overlay, "Overlay"),
    (BlendMode::Darken, "Darken"),
    (BlendMode::Lighten, "Lighten"),
    (BlendMode::ColorDodge, "ColorDodge"),
    (BlendMode::ColorBurn, "ColorBurn"),
    (BlendMode::HardLight, "HardLight"),
    (BlendMode::SoftLight, "SoftLight"),
    (BlendMode::Difference, "Difference"),
    (BlendMode::Exclusion, "Exclusion"),
    (BlendMode::Hue, "Hue"),
    (BlendMode::Saturation, "Saturation"),
    (BlendMode::Color, "Color"),
    (BlendMode::Luminosity, "Luminosity"),
];
fn fill(rect: Rect, rgb: [u8; 3]) -> Item {
    Item::Fill {
        path: rect.to_path(0.1),
        rule: FillRule::NonZero,
        paint: Paint::Solid(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 255)),
    }
}
fn clip() -> Item {
    Item::PushClip {
        path: Rect::new(24.0, 20.0, 72.0, 60.0).to_path(0.1),
        rule: FillRule::NonZero,
    }
}
fn foreground() -> Item {
    fill(Rect::new(12.0, 12.0, 84.0, 68.0), [51, 179, 102])
}
fn page(mode: BlendMode, case: usize) -> PageScene {
    let mut items = vec![fill(Rect::new(0.0, 0.0, 96.0, 80.0), [166, 77, 204])];
    let group = Item::PushGroup {
        alpha: 0.5,
        blend_mode: mode,
    };
    let clipped = vec![
        clip(),
        fill(Rect::new(0.0, 0.0, 96.0, 80.0), [102, 153, 204]),
        Item::PopClip,
    ];
    match case {
        0 => {
            items.extend(clipped);
            items.extend([group, foreground(), Item::PopGroup]);
        }
        1 => {
            items.extend([group, foreground(), Item::PopGroup]);
            items.extend(clipped);
        }
        2 => items.extend([group, clip(), foreground(), Item::PopClip, Item::PopGroup]),
        3 => items.extend([clip(), group, foreground(), Item::PopGroup, Item::PopClip]),
        _ => unreachable!(),
    }
    PageScene {
        width: 96.0,
        height: 80.0,
        items,
    }
}
fn stream(dict: &str, data: &str) -> Vec<u8> {
    format!(
        "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
    .into_bytes()
}
fn fixture(mode: &str, case: usize) -> Vec<u8> {
    let clipped = "q 24 20 48 40 re W n 0.4 0.6 0.8 rg 0 0 96 80 re f Q";
    let blended = "q /B gs /F Do Q";
    let content = match case {
        0 => format!("{clipped} {blended}"),
        1 => format!("{blended} {clipped}"),
        2 => blended.to_owned(),
        3 => format!("q 24 20 48 40 re W n {blended} Q"),
        _ => unreachable!(),
    };
    let form_clip = if case == 2 { "24 20 48 40 re W n" } else { "" };
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 96 80] /Contents 4 0 R /Resources << /ExtGState << /B << /BM /{mode} /ca 0.5 >> >> /XObject << /F 5 0 R >> >> >>").into_bytes(),
        stream("", &format!("0.650980392 0.301960784 0.8 rg 0 0 96 80 re f {content}")),
        stream("/Type /XObject /Subtype /Form /BBox [0 0 96 80] /Group << /S /Transparency /I true /CS /DeviceRGB >> /Resources << >>", &format!("{form_clip} 0.2 0.701960784 0.4 rg 12 12 72 56 re f")),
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
fn oracle(mode: &str, case: usize) -> Vec<u8> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "kitab-clip-blend-d48-{}-{}.pdf",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, fixture(mode, case)).unwrap();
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
    for _ in 0..200 {
        if !path.exists() || std::fs::remove_file(&path).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!path.exists());
    assert_eq!((result.width, result.height), (96, 80));
    let mut rgba = result.bgra;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    rgba
}
fn compare(actual: &[u8], expected: &[u8], label: &str) {
    assert_eq!(actual.len(), expected.len());
    for (index, (a, b)) in actual.iter().zip(expected).enumerate() {
        assert!(a.abs_diff(*b) <= 8, "{label} byte {index}: {a} vs {b}");
    }
}
#[test]
fn sibling_clips_and_clips_inside_blends_match_mupdf_on_pages_and_tiles() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for (mode, name) in MODES {
        for case in 0..3 {
            let page = page(mode, case);
            let reference = oracle(name, case);
            let (_, _, actual) = renderer.render_page_pixels(&page, 1.0).unwrap();
            compare(&actual, &reference, &format!("{name}/case{case}/page"));
            let bounds = page.item_bounds();
            // This tile crosses all clip edges; it cannot hoist the clip away.
            let tile = renderer
                .render_tile(&page, 1.0, (8, 8), (80, 64), Some(&bounds))
                .unwrap();
            let actual = renderer.read_pixels(&tile).unwrap();
            let mut crop = Vec::new();
            for y in 8..72 {
                crop.extend_from_slice(&reference[(y * 96 + 8) * 4..(y * 96 + 88) * 4]);
            }
            compare(&actual, &crop, &format!("{name}/case{case}/tile"));
        }
    }
}
#[test]
fn blends_inside_live_clips_keep_fallback_but_hoisted_tiles_match_mupdf() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for (mode, name) in MODES.into_iter().filter(|(m, _)| *m != BlendMode::Normal) {
        let page = page(mode, 3);
        assert!(matches!(
            scene::to_vello(&page, 1.0),
            Err(scene::Unsupported::BlendClip)
        ));
        assert!(matches!(
            scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(8.0, 8.0, 88.0, 72.0)),
            Err(scene::Unsupported::BlendClip)
        ));
        let reference = oracle(name, 3);
        compare(
            render_scene(&page, &SceneOptions::default()).data_as_u8_slice(),
            &reference,
            name,
        );
        let tile = renderer
            .render_tile(&page, 1.0, (32, 28), (32, 24), None)
            .unwrap();
        let actual = renderer.read_pixels(&tile).unwrap();
        let mut crop = Vec::new();
        for y in 28..52 {
            crop.extend_from_slice(&reference[(y * 96 + 32) * 4..(y * 96 + 64) * 4]);
        }
        compare(&actual, &crop, name);
    }
}
#[test]
fn mask_local_clip_scope_does_not_hide_inherited_clips() {
    let mask = MaskScene {
        kind: MaskKind::Alpha,
        background: None,
        transfer: None,
        items: vec![
            clip(),
            foreground(),
            Item::PopClip,
            Item::PushGroup {
                alpha: 1.0,
                blend_mode: BlendMode::Multiply,
            },
            foreground(),
            Item::PopGroup,
        ],
    };
    let mut page = PageScene {
        width: 96.0,
        height: 80.0,
        items: vec![Item::PushMask(Box::new(mask)), foreground(), Item::PopMask],
    };
    assert!(
        scene::to_vello(&page, 1.0).is_ok(),
        "mask-local clip already closed"
    );
    page.items.insert(0, clip());
    page.items.push(Item::PopClip);
    assert!(
        matches!(
            scene::to_vello(&page, 1.0),
            Err(scene::Unsupported::BlendClip)
        ),
        "outer clip is still active when mask drawings are encoded"
    );
}
