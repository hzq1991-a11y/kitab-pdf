//! Blend backend coverage. The CPU mapping is independently checked by blend_oracle.
#![cfg(windows)]
use kitab_pdf_scene::kurbo::{Rect, Shape};
use kitab_pdf_scene::{BlendMode, Color, FillRule, Item, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::{GpuRenderer, scene};

const MODES: [BlendMode; 16] = [
    BlendMode::Normal,
    BlendMode::Multiply,
    BlendMode::Screen,
    BlendMode::Overlay,
    BlendMode::Darken,
    BlendMode::Lighten,
    BlendMode::ColorDodge,
    BlendMode::ColorBurn,
    BlendMode::HardLight,
    BlendMode::SoftLight,
    BlendMode::Difference,
    BlendMode::Exclusion,
    BlendMode::Hue,
    BlendMode::Saturation,
    BlendMode::Color,
    BlendMode::Luminosity,
];
fn fill(rect: Rect, color: Color) -> Item {
    Item::Fill {
        path: rect.to_path(0.1),
        paint: Paint::Solid(color),
        rule: FillRule::NonZero,
    }
}
fn page(mode: BlendMode, alpha: f32) -> PageScene {
    PageScene {
        width: 96.0,
        height: 80.0,
        items: vec![
            fill(
                Rect::new(0.0, 0.0, 96.0, 80.0),
                Color::from_rgba8(166, 77, 204, 255),
            ),
            Item::PushGroup {
                alpha,
                blend_mode: mode,
            },
            fill(
                Rect::new(20.0, 20.0, 60.0, 60.0),
                Color::from_rgba8(51, 179, 102, 191),
            ),
            fill(
                Rect::new(40.0, 20.0, 76.0, 60.0),
                Color::from_rgba8(51, 179, 102, 191),
            ),
            Item::PopGroup,
        ],
    }
}
#[test]
fn all_blends_and_group_alpha_match_cpu_on_gpu() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for mode in MODES {
        for alpha in [1.0, 0.5] {
            let scene = page(mode, alpha);
            let gpu = renderer.render_page(&scene, 1.0).unwrap();
            let actual = renderer.read_pixels(&gpu).unwrap();
            let reference = render_scene(&scene, &SceneOptions::default());
            for (x, y) in [(30, 40), (48, 40), (68, 40), (4, 4)] {
                let offset = (y * 96 + x) * 4;
                for (a, b) in actual[offset..offset + 4]
                    .iter()
                    .zip(&reference.data_as_u8_slice()[offset..offset + 4])
                {
                    assert!(
                        a.abs_diff(*b) <= 5,
                        "{mode:?}/{alpha} ({x},{y}) GPU {:?} CPU {:?}",
                        &actual[offset..offset + 4],
                        &reference.data_as_u8_slice()[offset..offset + 4]
                    );
                }
            }
            assert_eq!(scene.monochrome_ink(), None);
        }
    }
}
#[test]
fn clipped_blending_fails_explicitly_before_encoding() {
    let mut page = page(BlendMode::Multiply, 1.0);
    page.items.insert(
        0,
        Item::PushClip {
            path: Rect::new(1.0, 1.0, 95.0, 79.0).to_path(0.1),
            rule: FillRule::NonZero,
        },
    );
    page.items.push(Item::PopClip);
    assert!(matches!(
        scene::to_vello(&page, 1.0),
        Err(scene::Unsupported::BlendClip)
    ));
    // The clip can be safely hoisted for an interior tile, enabling the GPU there.
    assert!(
        scene::to_vello_tile(
            &page,
            kitab_pdf_scene::kurbo::Affine::IDENTITY,
            Rect::new(20.0, 20.0, 60.0, 60.0)
        )
        .is_ok()
    );
}
