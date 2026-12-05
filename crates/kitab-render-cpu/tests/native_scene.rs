//! Native-scene rendering tests: synthetic items isolate the renderer from the PDF compiler.

use kitab_pdf_scene::{Color, FillRule, Item, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use vello_cpu::kurbo::BezPath;

fn inked(pixmap: &vello_cpu::Pixmap) -> usize {
    pixmap
        .data_as_u8_slice()
        .chunks_exact(4)
        .filter(|pixel| pixel[0] < 200)
        .count()
}

#[test]
fn fills_a_rect() {
    let mut path = BezPath::new();
    path.move_to((10.0, 10.0));
    path.line_to((90.0, 10.0));
    path.line_to((90.0, 90.0));
    path.line_to((10.0, 90.0));
    path.close_path();
    let scene = PageScene {
        width: 100.0,
        height: 100.0,
        items: vec![Item::Fill {
            path,
            paint: Paint::Solid(Color::BLACK),
            rule: FillRule::NonZero,
        }],
    };
    let pixmap = render_scene(
        &scene,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    let count = inked(&pixmap);
    assert!(
        count > 5000 && count < 7000,
        "filled {count} pixels, expected about 6400"
    );
}

#[test]
fn draws_a_checkerboard_image() {
    // 2x2 checkerboard stretched over 40x40 page pixels: both colours must survive.
    let mut rgba = Vec::with_capacity(2 * 2 * 4);
    for (index, value) in [0u8, 255, 255, 0].into_iter().enumerate() {
        rgba.extend_from_slice(&[value, value, value, 255]);
        let _ = index;
    }
    let mut quad_items = vec![Item::Image {
        width: 2,
        height: 2,
        rgba,
        // Pixels map through this matrix: a 2x2 image becomes a 40x40 box at (20, 20).
        matrix: [20.0, 0.0, 0.0, 20.0, 20.0, 20.0],
    }];
    // Clip to the page so nothing spills.
    quad_items.insert(
        0,
        Item::PushClip {
            path: {
                let mut clip = BezPath::new();
                clip.move_to((0.0, 0.0));
                clip.line_to((100.0, 0.0));
                clip.line_to((100.0, 100.0));
                clip.line_to((0.0, 100.0));
                clip.close_path();
                clip
            },
            rule: FillRule::NonZero,
        },
    );
    let scene = PageScene {
        width: 100.0,
        height: 100.0,
        items: quad_items,
    };
    let pixmap = render_scene(
        &scene,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    let data = pixmap.data_as_u8_slice();
    let at = |x: usize, y: usize| data[(y * 100 + x) * 4];
    // Image spans (20,20)..(60,60): top-left cell black, top-right cell white.
    assert_eq!(at(25, 25), 0, "top-left cell should be black");
    assert_eq!(at(55, 25), 255, "top-right cell should be white");
    assert_eq!(at(25, 55), 255, "bottom-left cell should be white");
    assert_eq!(at(55, 55), 0, "bottom-right cell should be black");
}

#[test]
fn paints_a_linear_gradient() {
    use kitab_pdf_scene::{Gradient, GradientKind, GradientStop};
    let mut path = BezPath::new();
    path.move_to((0.0, 0.0));
    path.line_to((100.0, 0.0));
    path.line_to((100.0, 20.0));
    path.line_to((0.0, 20.0));
    path.close_path();
    let red = Color {
        rgba: [1.0, 0.0, 0.0, 1.0],
    };
    let blue = Color {
        rgba: [0.0, 0.0, 1.0, 1.0],
    };
    let gradient = Gradient {
        kind: GradientKind::Linear {
            start: [0.0, 0.0],
            end: [100.0, 0.0],
        },
        stops: vec![
            GradientStop {
                offset: 0.0,
                color: red,
            },
            GradientStop {
                offset: 1.0,
                color: blue,
            },
        ],
        repeat: false,
    };
    let scene = PageScene {
        width: 100.0,
        height: 40.0,
        items: vec![Item::Fill {
            path,
            paint: Paint::Gradient(gradient),
            rule: FillRule::NonZero,
        }],
    };
    let pixmap = render_scene(
        &scene,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    let data = pixmap.data_as_u8_slice();
    let at = |x: usize, y: usize| {
        let offset = (y * 100 + x) * 4;
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let left = at(4, 10);
    let right = at(95, 10);
    assert!(
        left[0] > 200 && left[2] < 60,
        "left edge should be red, got {left:?}"
    );
    assert!(
        right[2] > 200 && right[0] < 60,
        "right edge should be blue, got {right:?}"
    );
    let middle = at(50, 10);
    assert!(
        middle[0] > 40 && middle[0] < 220,
        "middle should blend, got {middle:?}"
    );
}

#[test]
fn a_soft_mask_modulates_what_follows() {
    use kitab_pdf_scene::{MaskKind, MaskScene};

    let rect = |x: f64, width: f64| {
        let mut path = BezPath::new();
        path.move_to((x, 0.0));
        path.line_to((x + width, 0.0));
        path.line_to((x + width, 40.0));
        path.line_to((x, 40.0));
        path.close_path();
        path
    };
    let black = Paint::Solid(Color::BLACK);
    let white = Paint::Solid(Color {
        rgba: [1.0, 1.0, 1.0, 1.0],
    });
    // Luminosity mask: black on the left half, white on the right half.
    let mask = MaskScene {
        background: None,
        transfer: None,
        kind: MaskKind::Luminosity,
        items: vec![
            Item::Fill {
                path: rect(0.0, 50.0),
                paint: black,
                rule: FillRule::NonZero,
            },
            Item::Fill {
                path: rect(50.0, 50.0),
                paint: white,
                rule: FillRule::NonZero,
            },
        ],
    };
    let red = Paint::Solid(Color {
        rgba: [1.0, 0.0, 0.0, 1.0],
    });
    let scene = PageScene {
        width: 100.0,
        height: 40.0,
        items: vec![
            Item::PushMask(Box::new(mask)),
            Item::Fill {
                path: rect(0.0, 100.0),
                paint: red,
                rule: FillRule::NonZero,
            },
            Item::PopMask,
        ],
    };
    let pixmap = render_scene(
        &scene,
        &SceneOptions {
            scale: 1.0,
            white_background: true,
        },
    );
    let data = pixmap.data_as_u8_slice();
    let at = |x: usize| {
        let offset = (10 * 100 + x) * 4;
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let left = at(10);
    let right = at(90);
    assert!(
        left[0] > 200 && left[1] > 200,
        "masked-out half should stay white, got {left:?}"
    );
    assert!(
        right[0] > 200 && right[1] < 80,
        "unmasked half should be red, got {right:?}"
    );
}
