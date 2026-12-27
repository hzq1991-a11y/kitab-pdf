//! Local pixel checks for clip rules, glyph winding, affine strokes and soft-mask contents.

use kitab_pdf_scene::{
    Color, FillRule, Gradient, GradientKind, GradientStop, Item, MaskKind, MaskScene, PageScene,
    Paint,
};
use kitab_render_cpu::native::{SceneOptions, render_scene, render_scene_region};
use vello_cpu::kurbo::{Affine, BezPath, Cap, Join, Rect, Shape, Stroke, StrokeOpts};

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

fn fill(path: BezPath, paint: Paint, rule: FillRule) -> Item {
    Item::Fill { path, paint, rule }
}

fn black() -> Paint {
    Paint::Solid(Color::BLACK)
}

fn pixel(pixmap: &vello_cpu::Pixmap, x: usize, y: usize) -> [u8; 4] {
    let offset = (y * usize::from(pixmap.width()) + x) * 4;
    pixmap.data_as_u8_slice()[offset..offset + 4]
        .try_into()
        .unwrap()
}

fn ring() -> BezPath {
    let mut path = rect((8.0, 8.0, 88.0, 72.0));
    // Both contours have the same orientation; only EvenOdd makes a hole.
    path.extend(rect((32.0, 24.0, 64.0, 56.0)).elements().iter().copied());
    path
}

fn dirty_fill_rule(rule: FillRule) -> Item {
    fill(rect((-20.0, -20.0, -10.0, -10.0)), black(), rule)
}

#[test]
fn clip_rules_are_explicit_and_do_not_inherit_the_previous_fill() {
    for (rule, previous, hole) in [
        (FillRule::EvenOdd, FillRule::NonZero, [255, 255, 255, 255]),
        (FillRule::NonZero, FillRule::EvenOdd, [0, 0, 0, 255]),
    ] {
        let scene = page(vec![
            dirty_fill_rule(previous),
            Item::PushClip { path: ring(), rule },
            fill(rect((0.0, 0.0, 96.0, 80.0)), black(), FillRule::NonZero),
            Item::PopClip,
        ]);
        let pixels = render_scene(&scene, &SceneOptions::default());
        assert_eq!(pixel(&pixels, 16, 40), [0, 0, 0, 255], "ring: {rule:?}");
        assert_eq!(pixel(&pixels, 48, 40), hole, "center: {rule:?}");
        assert_eq!(pixel(&pixels, 3, 40), [255, 255, 255, 255]);
    }
}

#[test]
fn glyphs_use_nonzero_winding_on_pages_and_inside_masks() {
    let mut outline = rect((0.0, 0.0, 16.0, 16.0));
    outline.extend(rect((0.0, 0.0, 16.0, 16.0)).elements().iter().copied());
    for masked in [false, true] {
        let items = vec![
            dirty_fill_rule(FillRule::EvenOdd),
            Item::Glyph {
                outline: std::sync::Arc::new(outline.clone()),
                transform: Affine::translate((24.0, 24.0)) * Affine::scale(2.0),
                paint: black(),
            },
        ];
        let scene = if masked {
            page(vec![
                Item::PushMask(Box::new(MaskScene {
                    background: None,
                    transfer: None,
                    kind: MaskKind::Alpha,
                    items,
                })),
                fill(rect((0.0, 0.0, 96.0, 80.0)), black(), FillRule::NonZero),
                Item::PopMask,
            ])
        } else {
            page(items)
        };
        let pixels = render_scene(&scene, &SceneOptions::default());
        assert_eq!(pixel(&pixels, 40, 40), [0, 0, 0, 255], "masked={masked}");
        assert_eq!(pixel(&pixels, 16, 40), [255, 255, 255, 255]);
    }
}

fn assert_same_ink(reference: &vello_cpu::Pixmap, actual: &vello_cpu::Pixmap) {
    assert_eq!(reference.width(), actual.width());
    assert_eq!(reference.height(), actual.height());
    let mut sum = 0u64;
    let mut ink = 0usize;
    let mut missing = 0usize;
    for (reference, actual) in reference
        .data_as_u8_slice()
        .chunks_exact(4)
        .zip(actual.data_as_u8_slice().chunks_exact(4))
    {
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
            missing += usize::from(delta > 32);
        }
    }
    assert!(ink > 50, "the reference must contain a visible drawing");
    let mean = sum as f64 / ink as f64;
    let fraction = missing as f64 / ink as f64;
    assert!(mean < 3.0, "ink-region mean delta {mean}");
    assert!(fraction < 0.03, "ink-region over32 {fraction}");
}

#[test]
fn affine_strokes_preserve_caps_joins_miter_limits_and_dashes() {
    let mut path = BezPath::new();
    path.move_to((6.0, 24.0));
    path.line_to((18.0, 6.0));
    path.line_to((22.0, 26.0));
    path.line_to((38.0, 12.0));
    let transform = Affine::new([1.6, 0.2, 0.45, 1.8, 6.0, 5.0]);
    for (cap, join, miter, dashes) in [
        (Cap::Butt, Join::Bevel, 4.0, Vec::new()),
        (Cap::Square, Join::Miter, 1.1, vec![8.0, 5.0]),
        (Cap::Round, Join::Miter, 10.0, Vec::new()),
        (Cap::Round, Join::Round, 4.0, vec![10.0, 7.0]),
    ] {
        let stroke = Stroke::new(5.0)
            .with_caps(cap)
            .with_join(join)
            .with_miter_limit(miter)
            .with_dashes(1.5, dashes);
        // Expand in user space independently of the backend's stroke item translation.
        let outline = vello_cpu::kurbo::stroke(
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
        assert_same_ink(
            &render_scene(&reference, &SceneOptions::default()),
            &render_scene(&actual, &SceneOptions::default()),
        );
    }
}

fn page_paints() -> Vec<Paint> {
    vec![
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
    ]
}

#[test]
fn glyph_and_stroke_paints_stay_in_page_coordinates() {
    let transform = Affine::translate((12.0, 18.0)) * Affine::scale_non_uniform(2.0, 1.5);
    let glyph = rect((0.0, 0.0, 32.0, 20.0));
    let mut line = BezPath::new();
    line.move_to((0.0, 10.0));
    line.line_to((32.0, 10.0));
    let stroke = Stroke::new(12.0).with_caps(Cap::Butt);
    let outline = vello_cpu::kurbo::stroke(
        line.elements().iter().copied(),
        &stroke,
        &StrokeOpts::default(),
        0.01,
    );
    for paint in page_paints() {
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
            // Leave an image paint active immediately before the local geometry, too.
            let actual = page(vec![
                Item::Image {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                    matrix: [1.0, 0.0, 0.0, 1.0, -10.0, -10.0],
                },
                actual,
            ]);
            assert_same_ink(
                &render_scene(&reference, &SceneOptions::default()),
                &render_scene(&actual, &SceneOptions::default()),
            );
        }
    }
}

#[test]
fn soft_masks_render_clipped_images_and_composite_groups_once() {
    for kind in [MaskKind::Alpha, MaskKind::Luminosity] {
        let scene = page(vec![
            Item::PushMask(Box::new(MaskScene {
                background: None,
                transfer: None,
                kind,
                items: vec![
                    Item::PushClip {
                        path: ring(),
                        rule: FillRule::EvenOdd,
                    },
                    Item::PushGroup {
                        alpha: 0.5,
                        blend_mode: kitab_pdf_scene::BlendMode::Normal,
                    },
                    Item::Image {
                        width: 1,
                        height: 1,
                        rgba: vec![255, 255, 255, 255],
                        matrix: [96.0, 0.0, 0.0, 80.0, 0.0, 0.0],
                    },
                    // Overlap the image: group opacity must still be applied only once.
                    fill(
                        rect((8.0, 8.0, 24.0, 72.0)),
                        Paint::Solid(Color::from_rgba8(255, 255, 255, 255)),
                        FillRule::NonZero,
                    ),
                    Item::PopGroup,
                    Item::PopClip,
                ],
            })),
            fill(rect((0.0, 0.0, 96.0, 80.0)), black(), FillRule::NonZero),
            Item::PopMask,
        ]);
        let pixels = render_scene(&scene, &SceneOptions::default());
        for x in [16, 80] {
            let value = pixel(&pixels, x, 40)[0];
            assert!(
                (125..=132).contains(&value),
                "mask {kind:?}, x={x}: {value}"
            );
        }
        assert_eq!(pixel(&pixels, 48, 40), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 3, 40), [255, 255, 255, 255]);
    }
}

#[test]
fn hairlines_keep_one_device_pixel_and_user_space_dashes_at_each_zoom() {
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
        let pixels = render_scene(
            &scene,
            &SceneOptions {
                scale,
                white_background: true,
            },
        );
        let ink_at = |x: f64| -> u32 {
            (0..usize::from(pixels.height()))
                .map(|y| 255 - u32::from(pixel(&pixels, (x * scale) as usize, y)[0]))
                .sum()
        };
        assert!(
            (250..=260).contains(&ink_at(26.0)),
            "hairline width at scale={scale}"
        );
        assert_eq!(
            ink_at(36.0),
            0,
            "dash gap must scale in user space at scale={scale}"
        );
    }
}

#[test]
fn fractional_edge_clips_match_the_full_page_when_rendered_as_a_tile() {
    let scene = page(vec![
        Item::PushClip {
            path: rect((20.25, 12.75, 70.5, 65.25)),
            rule: FillRule::EvenOdd,
        },
        Item::PushClip {
            path: ring(),
            rule: FillRule::EvenOdd,
        },
        fill(rect((0.0, 0.0, 96.0, 80.0)), black(), FillRule::NonZero),
        Item::PopClip,
        Item::PopClip,
    ]);
    let full = render_scene(&scene, &SceneOptions::default());
    let tile = render_scene_region(&scene, &SceneOptions::default(), (20.0, 12.0, 76.0, 72.0));
    for y in 0..60 {
        for x in 0..56 {
            assert_eq!(
                pixel(&tile, x, y),
                pixel(&full, x + 20, y + 12),
                "tile pixel ({x},{y})"
            );
        }
    }
}
