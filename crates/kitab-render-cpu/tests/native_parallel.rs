//! Pixel parity and state isolation when a pooled context is resized and reused.
use kitab_pdf_scene::{Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_into_with_settings};
use vello_cpu::{
    RenderSettings,
    kurbo::{Rect, Shape},
};

fn rect(x: f64, y: f64, w: f64, h: f64, color: Color) -> Item {
    Item::Fill {
        path: Rect::new(x, y, x + w, y + h).to_path(0.1),
        paint: Paint::Solid(color),
        rule: FillRule::NonZero,
    }
}
fn page(width: f32, height: f32) -> PageScene {
    PageScene {
        width,
        height,
        items: vec![
            Item::PushClip {
                path: Rect::new(3.25, 2.5, 600.0, 700.0).to_path(0.1),
                rule: FillRule::NonZero,
            },
            Item::PushGroup {
                alpha: 0.63,
                blend_mode: kitab_pdf_scene::BlendMode::Normal,
            },
            rect(0.75, 0.5, 300.0, 600.0, Color::from_rgba8(180, 30, 70, 187)),
            rect(
                50.25,
                40.75,
                450.5,
                310.5,
                Color::from_rgba8(20, 200, 80, 207),
            ),
            Item::Image {
                width: 2,
                height: 2,
                rgba: vec![
                    210, 40, 90, 120, 35, 170, 80, 255, 0, 90, 210, 60, 190, 100, 10, 193,
                ],
                matrix: [60.0, 0.0, 0.0, 40.0, 35.25, 30.75],
            },
            Item::PopGroup,
            Item::PopClip,
            Item::PushMask(Box::new(MaskScene {
                background: None,
                transfer: None,
                kind: MaskKind::Luminosity,
                items: vec![rect(
                    0.25,
                    0.5,
                    400.25,
                    350.75,
                    Color::from_rgba8(150, 150, 150, 255),
                )],
            })),
            rect(
                150.25,
                110.75,
                350.5,
                400.5,
                Color::from_rgba8(15, 35, 220, 180),
            ),
            Item::PopMask,
        ],
    }
}
fn draw(scene: &PageScene, scale: f64, white: bool, threads: u16) -> Vec<u8> {
    let width = (f64::from(scene.width) * scale).round().max(1.0) as usize;
    let height = (f64::from(scene.height) * scale).round().max(1.0) as usize;
    let mut buffer = vec![0x5a; width * height * 4];
    render_into_with_settings(
        scene,
        &SceneOptions {
            scale,
            white_background: white,
        },
        &mut buffer,
        RenderSettings {
            num_threads: threads,
            ..Default::default()
        },
    );
    buffer
}
#[test]
fn pooled_clips_groups_images_masks_and_resize_match_serial() {
    for (width, height, scale, white) in [
        (613.0, 797.0, 1.31, true),
        (173.0, 251.0, 2.0, false),
        (803.0, 1044.0, 1.0, true),
    ] {
        let scene = page(width, height);
        let serial = draw(&scene, scale, white, 0);
        assert_eq!(draw(&scene, scale, white, 4), serial);
        // Clear all previous clips/images/masks and cover a different viewport with transparent pixels.
        let blank = PageScene {
            width: 107.0,
            height: 101.0,
            items: Vec::new(),
        };
        assert!(draw(&blank, 1.0, false, 4).iter().all(|b| *b == 0));
        assert_eq!(draw(&scene, scale, white, 4), serial);
    }
}
#[test]
fn concurrent_fallback_requests_keep_independent_pixels() {
    std::thread::scope(|scope| {
        for (width, height) in [(151.0, 213.0), (307.0, 409.0), (613.0, 797.0)] {
            scope.spawn(move || {
                let scene = page(width, height);
                assert_eq!(draw(&scene, 1.31, true, 4), draw(&scene, 1.31, true, 0));
            });
        }
    });
}
