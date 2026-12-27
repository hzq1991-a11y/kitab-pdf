//! The CPU fallback must use the compiled page's index without changing a byte.
use std::sync::Arc;

use kitab_pdf_scene::{
    BlendMode, Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint, SceneIndex,
};
use kitab_render_cpu::native::{
    SceneOptions, render_with_transform, render_with_transform_indexed_cached,
};
use vello_cpu::kurbo::{Affine, BezPath, Rect, Shape};

fn fill(rect: Rect, rgba: [u8; 4]) -> Item {
    Item::Fill {
        path: BezPath::from_vec(rect.path_elements(0.1).collect()),
        paint: Paint::Solid(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])),
        rule: FillRule::NonZero,
    }
}

fn clip(rect: Rect) -> Item {
    Item::PushClip {
        path: BezPath::from_vec(rect.path_elements(0.1).collect()),
        rule: FillRule::NonZero,
    }
}

fn dense_page() -> PageScene {
    let mut seed = 0x1234_5678_9abc_def0u64;
    let mut items = vec![fill(
        Rect::new(0.0, 0.0, 180.0, 140.0),
        [245, 242, 230, 255],
    )];
    for i in 0..900 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x = ((seed >> 20) % 174) as f64 + 3.0;
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let y = ((seed >> 20) % 134) as f64 + 3.0;
        let rect = Rect::new(x, y, x + 2.6, y + 2.6);
        let paint = [
            ((i * 17) % 256) as u8,
            ((i * 43) % 256) as u8,
            ((i * 79) % 256) as u8,
            180,
        ];
        if i % 3 == 0 {
            items.push(clip(rect));
            items.push(fill(rect, paint));
            items.push(Item::PopClip);
        } else {
            items.push(fill(rect, paint));
        }
    }
    items.extend([
        Item::PushGroup {
            alpha: 0.6,
            blend_mode: BlendMode::Multiply,
        },
        Item::PushClip {
            path: BezPath::from_vec(
                Rect::new(20.0, 24.0, 125.0, 99.0)
                    .path_elements(0.1)
                    .collect(),
            ),
            rule: FillRule::NonZero,
        },
        fill(Rect::new(25.0, 29.0, 70.0, 80.0), [220, 60, 30, 210]),
        Item::PopClip,
        fill(Rect::new(79.0, 40.0, 112.0, 98.0), [30, 90, 220, 180]),
        Item::PopGroup,
        Item::PushMask(Box::new(MaskScene {
            kind: MaskKind::Alpha,
            items: vec![fill(Rect::new(90.0, 12.0, 176.0, 48.0), [0, 0, 0, 180])],
            background: None,
            transfer: None,
        })),
        fill(Rect::new(91.0, 13.0, 176.0, 48.0), [15, 140, 70, 255]),
        Item::PopMask,
    ]);
    PageScene {
        width: 180.0,
        height: 140.0,
        items,
    }
}

#[test]
fn indexed_cpu_tiles_are_byte_identical_for_rotations_and_scales() {
    let page = Arc::new(dense_page());
    let index = SceneIndex::new(&page);
    assert!(index.is_valid());
    for (rot, rotation) in [0.0, 90.0, 180.0, 270.0].into_iter().enumerate() {
        for scale in [0.73, 1.37, 2.95] {
            let (width, height, turn) = match rot {
                1 => (
                    f64::from(page.height),
                    f64::from(page.width),
                    Affine::new([0.0, 1.0, -1.0, 0.0, f64::from(page.height), 0.0]),
                ),
                2 => (
                    f64::from(page.width),
                    f64::from(page.height),
                    Affine::new([
                        -1.0,
                        0.0,
                        0.0,
                        -1.0,
                        f64::from(page.width),
                        f64::from(page.height),
                    ]),
                ),
                3 => (
                    f64::from(page.height),
                    f64::from(page.width),
                    Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, f64::from(page.width)]),
                ),
                _ => (
                    f64::from(page.width),
                    f64::from(page.height),
                    Affine::IDENTITY,
                ),
            };
            let (tw, th) = (77u16, 61u16);
            let (tx, ty) = ((width * scale / 3.0) as f64, (height * scale / 4.0) as f64);
            let base = Affine::translate((-tx, -ty)) * Affine::scale(scale) * turn;
            let options = SceneOptions {
                scale,
                white_background: true,
            };
            let legacy = render_with_transform(&page, &options, tw, th, base);
            let indexed =
                render_with_transform_indexed_cached(&page, &options, tw, th, base, None, &index);
            assert_eq!(
                legacy.data_as_u8_slice(),
                indexed.data_as_u8_slice(),
                "rotation {rotation} scale {scale}"
            );
        }
    }
}
