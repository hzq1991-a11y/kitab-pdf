//! Backend regressions with analytic pixels and independently expanded stroke geometry.
#![cfg(windows)]

use kitab_pdf_scene::{
    Color, FillRule, Gradient, GradientKind, GradientStop, Item, PageScene, Paint,
};
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_render_gpu::GpuRenderer;
use vello::kurbo::{Affine, BezPath, Cap, Join, Rect, Shape, Stroke, StrokeOpts};

fn page(items: Vec<Item>) -> PageScene {
    PageScene {
        width: 96.0,
        height: 80.0,
        items,
    }
}

fn rect(bounds: (f64, f64, f64, f64)) -> BezPath {
    Rect::new(bounds.0, bounds.1, bounds.2, bounds.3).to_path(0.01)
}

fn black() -> Paint {
    Paint::Solid(Color::BLACK)
}

fn fill(path: BezPath, paint: Paint, rule: FillRule) -> Item {
    Item::Fill { path, paint, rule }
}

fn pixel(data: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
    let offset = (y * width + x) * 4;
    data[offset..offset + 4].try_into().unwrap()
}

fn assert_ink_matches(reference: &[u8], actual: &[u8]) {
    assert_eq!(reference.len(), actual.len());
    let mut ink = 0usize;
    let mut sum = 0u64;
    let mut over32 = 0usize;
    for (reference, actual) in reference.chunks_exact(4).zip(actual.chunks_exact(4)) {
        if reference[..3]
            .iter()
            .chain(&actual[..3])
            .any(|value| *value < 250)
        {
            ink += 1;
            let delta = (0..3)
                .map(|channel| reference[channel].abs_diff(actual[channel]))
                .max()
                .unwrap();
            sum += u64::from(delta);
            over32 += usize::from(delta > 32);
        }
    }
    assert!(ink > 50, "the reference must have visible ink");
    let mean = sum as f64 / ink as f64;
    let fraction = over32 as f64 / ink as f64;
    assert!(mean < 3.0, "ink-region mean delta {mean}");
    assert!(fraction < 0.03, "ink-region over32 {fraction}");
}

#[test]
fn even_odd_holes_and_fractional_clip_edges_survive_gpu_tiles() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let mut ring = rect((8.0, 8.0, 88.0, 72.0));
    ring.extend(rect((32.0, 24.0, 64.0, 56.0)).elements().iter().copied());
    let scene = page(vec![
        Item::PushClip {
            path: rect((20.25, 12.75, 70.5, 65.25)),
            rule: FillRule::NonZero,
        },
        Item::PushClip {
            path: ring,
            rule: FillRule::EvenOdd,
        },
        fill(rect((0.0, 0.0, 96.0, 80.0)), black(), FillRule::NonZero),
        Item::PopClip,
        Item::PopClip,
    ]);
    let bounds = scene.item_bounds();
    let tile = renderer
        .render_tile(&scene, 1.0, (20, 12), (56, 60), Some(&bounds))
        .unwrap();
    let actual = renderer.read_pixels(&tile).unwrap();
    let reference = render_scene_region(&scene, &SceneOptions::default(), (20.0, 12.0, 76.0, 72.0));
    assert_ink_matches(reference.data_as_u8_slice(), &actual);
    assert_eq!(pixel(&actual, 56, 4, 24), [0, 0, 0, 255]);
    assert_eq!(
        pixel(&actual, 56, 28, 28),
        [255, 255, 255, 255],
        "EvenOdd hole"
    );
    let edge = pixel(&actual, 56, 0, 8)[0];
    assert!(
        (1..255).contains(&edge),
        "fractional clip edge must keep its coverage: {edge}"
    );
}

#[test]
fn gpu_glyphs_use_nonzero_even_after_an_even_odd_fill() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let mut outline = rect((0.0, 0.0, 16.0, 16.0));
    outline.extend(rect((0.0, 0.0, 16.0, 16.0)).elements().iter().copied());
    let scene = page(vec![
        fill(
            rect((-20.0, -20.0, -10.0, -10.0)),
            black(),
            FillRule::EvenOdd,
        ),
        Item::Glyph {
            outline: std::sync::Arc::new(outline),
            transform: Affine::translate((24.0, 24.0)) * Affine::scale(2.0),
            paint: black(),
        },
    ]);
    let (width, _, pixels) = renderer.render_page_pixels(&scene, 1.0).unwrap();
    assert_eq!(pixel(&pixels, width as usize, 40, 40), [0, 0, 0, 255]);
}

#[test]
fn affine_gpu_strokes_preserve_caps_joins_miters_and_dash_patterns() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let mut path = BezPath::new();
    path.move_to((6.0, 24.0));
    path.line_to((18.0, 6.0));
    path.line_to((22.0, 26.0));
    path.line_to((38.0, 12.0));
    let transform = Affine::new([1.6, 0.2, 0.45, 1.8, 6.0, 5.0]);
    for (cap, join, miter, dashes) in [
        (Cap::Butt, Join::Bevel, 4.0, Vec::new()),
        (Cap::Square, Join::Miter, 1.1, vec![8.0, 5.0]),
        (Cap::Square, Join::Miter, 10.0, Vec::new()),
    ] {
        let stroke = Stroke::new(5.0)
            .with_caps(cap)
            .with_join(join)
            .with_miter_limit(miter)
            .with_dashes(1.5, dashes);
        let outline = vello::kurbo::stroke(
            path.elements().iter().copied(),
            &stroke,
            &StrokeOpts::default(),
            0.01,
        );
        let reference = page(vec![fill(transform * outline, black(), FillRule::NonZero)]);
        let actual = page(vec![Item::Stroke {
            path: path.clone(),
            paint: black(),
            stroke,
            transform,
        }]);
        let (_, _, reference) = renderer.render_page_pixels(&reference, 1.0).unwrap();
        let (_, _, actual) = renderer.render_page_pixels(&actual, 1.0).unwrap();
        assert_ink_matches(&reference, &actual);
    }
}

#[test]
fn page_space_paints_match_expanded_geometry_for_glyphs_and_strokes() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let transform = Affine::translate((12.0, 18.0)) * Affine::scale_non_uniform(2.0, 1.5);
    let glyph = rect((0.0, 0.0, 32.0, 20.0));
    let mut line = BezPath::new();
    line.move_to((0.0, 10.0));
    line.line_to((32.0, 10.0));
    let stroke = Stroke::new(12.0).with_caps(Cap::Butt);
    let outline = vello::kurbo::stroke(
        line.elements().iter().copied(),
        &stroke,
        &StrokeOpts::default(),
        0.01,
    );
    let paints = [
        Paint::Gradient(Gradient {
            kind: GradientKind::Linear {
                start: [0.0, 0.0],
                end: [96.0, 0.0],
            },
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::BLACK,
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::from_rgba8(255, 255, 255, 255),
                },
            ],
            repeat: false,
        }),
        Paint::Image {
            width: 2,
            height: 1,
            rgba: vec![0, 0, 0, 255, 255, 255, 255, 255],
            matrix: [48.0, 0.0, 0.0, 80.0, 0.0, 0.0],
        },
    ];
    for paint in paints {
        for (geometry, actual) in [
            (
                glyph.clone(),
                Item::Glyph {
                    outline: std::sync::Arc::new(glyph.clone()),
                    transform,
                    paint: paint.clone(),
                },
            ),
            (
                outline.clone(),
                Item::Stroke {
                    path: line.clone(),
                    paint: paint.clone(),
                    stroke: stroke.clone(),
                    transform,
                },
            ),
        ] {
            let reference = page(vec![fill(
                transform * geometry,
                paint.clone(),
                FillRule::NonZero,
            )]);
            let actual = page(vec![actual]);
            let (_, _, reference) = renderer.render_page_pixels(&reference, 1.0).unwrap();
            let (_, _, actual) = renderer.render_page_pixels(&actual, 1.0).unwrap();
            assert_ink_matches(&reference, &actual);
        }
    }
}

#[test]
fn gpu_hairlines_keep_one_device_pixel_and_dash_in_user_space() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let mut path = BezPath::new();
    path.move_to((8.0, 10.0));
    path.line_to((40.0, 10.0));
    let scene = page(vec![Item::Stroke {
        path,
        paint: black(),
        stroke: Stroke::new(0.0)
            .with_caps(Cap::Butt)
            .with_dashes(0.0, [4.0, 4.0]),
        transform: Affine::new([2.0, 0.0, 0.0, 3.0, 8.0, 0.5]),
    }]);
    for scale in [1.0, 3.0] {
        let (width, height, pixels) = renderer.render_page_pixels(&scene, scale).unwrap();
        let ink_at = |x: f64| -> u32 {
            (0..height as usize)
                .map(|y| {
                    255 - u32::from(pixel(&pixels, width as usize, (x * scale) as usize, y)[0])
                })
                .sum()
        };
        assert!(
            (250..=260).contains(&ink_at(26.0)),
            "hairline width at scale={scale}"
        );
        assert_eq!(ink_at(36.0), 0, "dash gap at scale={scale}");
    }
}
