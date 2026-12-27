//! Soft masks apply to an isolated, completed source before page composition.
#![cfg(windows)]

use kitab_pdf_scene::kurbo::{Affine, BezPath, Rect, Shape};
use kitab_pdf_scene::{BlendMode, Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::{GpuRenderer, scene};

fn fill(rect: Rect, rgba: [u8; 4]) -> Item {
    Item::Fill {
        path: rect.to_path(0.1),
        paint: Paint::Solid(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])),
        rule: FillRule::NonZero,
    }
}
fn ring() -> BezPath {
    let mut path = Rect::new(6.25, 5.5, 89.5, 75.25).to_path(0.1);
    path.extend(Rect::new(32.0, 20.0, 64.0, 60.0).to_path(0.1));
    path
}
fn make_mask(kind: MaskKind, opacity: u8, clipped: bool) -> MaskScene {
    let mut items = vec![];
    if clipped {
        items.push(Item::PushClip {
            path: ring(),
            rule: FillRule::EvenOdd,
        });
    }
    items.push(Item::PushGroup {
        alpha: 0.5,
        blend_mode: BlendMode::Normal,
    });
    items.push(fill(
        Rect::new(0.0, 0.0, 96.0, 80.0),
        [255, 255, 255, opacity],
    ));
    items.push(fill(
        Rect::new(10.0, 10.0, 70.0, 70.0),
        [255, 255, 255, opacity],
    ));
    items.push(Item::PopGroup);
    if clipped {
        items.push(Item::PopClip);
    }
    MaskScene {
        kind,
        items,
        background: None,
        transfer: None,
    }
}
fn page(mask: MaskScene, nested: bool, blend: BlendMode) -> PageScene {
    let mut items = vec![
        fill(Rect::new(0.0, 0.0, 96.0, 80.0), [50, 90, 170, 255]),
        Item::PushGroup {
            alpha: 0.8,
            blend_mode: blend,
        },
        Item::PushMask(Box::new(mask)),
    ];
    if nested {
        items.push(Item::PushMask(Box::new(MaskScene {
            kind: MaskKind::Alpha,
            background: None,
            transfer: None,
            items: vec![fill(Rect::new(0.0, 0.0, 96.0, 80.0), [0, 0, 0, 128])],
        })));
    }
    // Overlapping glyphs belong to one source and must not receive the mask twice.
    for x in [10.0, 30.0] {
        items.push(Item::Glyph {
            outline: std::sync::Arc::new(Rect::new(0.0, 0.0, 48.0, 54.0).to_path(0.1)),
            transform: Affine::translate((x, 13.0)),
            paint: Paint::Solid(Color::from_rgba8(180, 60, 20, 255)),
        });
    }
    if nested {
        items.push(Item::PopMask);
    }
    items.extend([Item::PopMask, Item::PopGroup]);
    PageScene {
        width: 96.0,
        height: 80.0,
        items,
    }
}
fn assert_pixels(actual: &[u8], expected: &[u8], label: &str) {
    assert_eq!(actual.len(), expected.len(), "{label}");
    let sum: u64 = actual
        .iter()
        .zip(expected)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let over8 = actual
        .chunks_exact(4)
        .zip(expected.chunks_exact(4))
        .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 8))
        .count();
    let mean = sum as f64 / actual.len() as f64;
    assert!(
        mean < 0.8 && over8 * 100 < actual.len() / 4,
        "{label}: mean={mean:.4}, pixels over8={over8}"
    );
}

#[test]
fn masks_keep_backdrop_overlap_nested_groups_and_tile_coordinates() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for kind in [MaskKind::Alpha, MaskKind::Luminosity] {
        for (clipped, nested, blend) in [
            (false, false, BlendMode::Normal),
            (true, false, BlendMode::Normal),
            (true, true, BlendMode::Normal),
            (false, true, BlendMode::Multiply),
        ] {
            let page = page(make_mask(kind, 192, clipped), nested, blend);
            for scale in [1.0, 1.3125, 2.0] {
                let cpu = render_scene(
                    &page,
                    &SceneOptions {
                        scale,
                        white_background: true,
                    },
                );
                let image = renderer.render_page(&page, scale).unwrap();
                let actual = renderer.read_pixels(&image).unwrap();
                let label = format!("{kind:?}/{clipped}/{nested}/{blend:?}/{scale}");
                assert_pixels(&actual, cpu.data_as_u8_slice(), &label);
                let tile = renderer
                    .render_tile(&page, scale, (9, 11), (60, 48), None)
                    .unwrap();
                let actual = renderer.read_pixels(&tile).unwrap();
                let mut expected = Vec::new();
                for y in 11..59 {
                    let start = (y * image.width as usize + 9) * 4;
                    expected.extend_from_slice(&cpu.data_as_u8_slice()[start..start + 60 * 4]);
                }
                assert_pixels(&actual, &expected, &format!("tile {label}"));
                renderer.release_textures();
            }
        }
    }
}

#[test]
fn luminosity_backdrop_and_alpha_mask_color_have_their_own_meaning() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for kind in [MaskKind::Alpha, MaskKind::Luminosity] {
        let mut mask = MaskScene {
            kind,
            background: None,
            transfer: None,
            items: vec![
                Item::PushClip {
                    path: Rect::new(16.0, 16.0, 80.0, 64.0).to_path(0.1),
                    rule: FillRule::NonZero,
                },
                fill(
                    Rect::new(0.0, 0.0, 96.0, 80.0),
                    if kind == MaskKind::Luminosity {
                        [128, 128, 128, 128]
                    } else {
                        [255, 0, 0, 128]
                    },
                ),
                Item::PopClip,
            ],
        };
        if kind == MaskKind::Luminosity {
            mask.background = Some(Color::from_rgba8(64, 64, 64, 255));
        }
        let page = page(mask, false, BlendMode::Normal);
        let cpu = render_scene(&page, &SceneOptions::default());
        let image = renderer.render_page(&page, 1.0).unwrap();
        let actual = renderer.read_pixels(&image).unwrap();
        assert_pixels(
            &actual,
            cpu.data_as_u8_slice(),
            &format!("backdrop {kind:?}"),
        );
    }
}

#[test]
fn colored_luminosity_requires_pdf_color_conversion_but_alpha_ignores_background() {
    let mut mask = make_mask(MaskKind::Luminosity, 255, false);
    mask.items = vec![fill(Rect::new(0.0, 0.0, 96.0, 80.0), [255, 0, 0, 255])];
    assert!(matches!(
        scene::to_vello(&page(mask.clone(), false, BlendMode::Normal), 1.0),
        Err(scene::Unsupported::SoftMask)
    ));
    mask.items.clear();
    mask.background = Some(Color::from_rgba8(255, 0, 0, 255));
    assert!(matches!(
        scene::to_vello(&page(mask.clone(), false, BlendMode::Normal), 1.0),
        Err(scene::Unsupported::SoftMask)
    ));
    mask.kind = MaskKind::Alpha;
    let scene = page(mask, false, BlendMode::Normal);
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let image = renderer.render_page(&scene, 1.0).unwrap();
    let actual = renderer.read_pixels(&image).unwrap();
    assert!(
        actual
            .chunks_exact(4)
            .all(|pixel| pixel == [50, 90, 170, 255])
    );
}

#[test]
fn transfer_functions_fail_before_encoding_but_identity_is_supported() {
    let mut mask = make_mask(MaskKind::Luminosity, 255, false);
    mask.transfer = Some(Box::new(std::array::from_fn(|index| 255 - index as u8)));
    let rejected = page(mask.clone(), false, BlendMode::Normal);
    assert!(matches!(
        scene::to_vello(&rejected, 1.0),
        Err(scene::Unsupported::SoftMask)
    ));
    mask.transfer = Some(Box::new(std::array::from_fn(|index| index as u8)));
    assert!(scene::to_vello(&page(mask, false, BlendMode::Normal), 1.0).is_ok());
}

#[test]
fn fractional_page_edges_are_not_clipped_again_by_mask_composition_layers() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for kind in [MaskKind::Alpha, MaskKind::Luminosity] {
        let rect = Rect::new(0.0, 0.0, 95.75, 79.75);
        let scene = PageScene {
            width: 95.75,
            height: 79.75,
            items: vec![
                Item::PushGroup {
                    alpha: 1.0,
                    blend_mode: BlendMode::Normal,
                },
                Item::PushMask(Box::new(MaskScene {
                    kind,
                    background: None,
                    transfer: None,
                    items: vec![
                        Item::PushGroup {
                            alpha: 1.0,
                            blend_mode: BlendMode::Normal,
                        },
                        fill(rect, [255; 4]),
                        Item::PopGroup,
                    ],
                })),
                fill(rect, [0, 0, 0, 255]),
                Item::PopMask,
                Item::PopGroup,
            ],
        };
        for scale in [1.0, 1.3, 2.0] {
            let cpu = render_scene(
                &scene,
                &SceneOptions {
                    scale,
                    white_background: true,
                },
            );
            let image = renderer.render_page(&scene, scale).unwrap();
            let actual = renderer.read_pixels(&image).unwrap();
            let control_scene = PageScene {
                width: scene.width,
                height: scene.height,
                items: vec![fill(rect, [0, 0, 0, 255])],
            };
            let control_image = renderer.render_page(&control_scene, scale).unwrap();
            let control = renderer.read_pixels(&control_image).unwrap();
            assert_pixels(
                &actual,
                cpu.data_as_u8_slice(),
                "fractional full-bleed mask",
            );
            for (x, y) in [
                (image.width - 1, image.height / 2),
                (image.width / 2, image.height - 1),
            ] {
                let at = (y * image.width + x) as usize * 4;
                // The same white-mask and black-source geometry have the
                // same coverage. Derive it from the independently rendered
                // unmasked control, so AA differences between CPU/GPU cannot
                // disguise an extra multiplication by a layer's page clip.
                let coverage = 255 - u32::from(control[at]);
                let expected = 255 - ((coverage * coverage + 127) / 255) as u8;
                assert!(
                    actual[at..at + 3]
                        .iter()
                        .all(|value| value.abs_diff(expected) <= 3),
                    "{kind:?}/{scale} ({x},{y}) GPU {:?}, one-geometry control {:?}, expected {expected}",
                    &actual[at..at + 4],
                    &control[at..at + 4]
                );
            }
        }
    }
}

#[test]
fn empty_sparse_and_deep_masks_do_not_leave_unmasked_source() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    for kind in [MaskKind::Alpha, MaskKind::Luminosity] {
        for items in [
            vec![],
            vec![fill(Rect::new(42.0, 30.0, 43.0, 31.0), [255; 4])],
        ] {
            let mask = MaskScene {
                kind,
                items,
                background: None,
                transfer: None,
            };
            let page = page(mask, false, BlendMode::Normal);
            let cpu = render_scene(&page, &SceneOptions::default());
            let image = renderer.render_page(&page, 1.0).unwrap();
            let actual = renderer.read_pixels(&image).unwrap();
            assert_pixels(&actual, cpu.data_as_u8_slice(), "empty/sparse mask");
            for (x, y) in [(12, 15), (50, 25), (74, 65)] {
                let at = (y * 96 + x) * 4;
                assert_eq!(&actual[at..at + 4], &[50, 90, 170, 255]);
            }
        }
    }
    let mut deep = make_mask(MaskKind::Alpha, 255, false);
    for _ in 0..66 {
        deep = MaskScene {
            kind: MaskKind::Alpha,
            items: vec![Item::PushMask(Box::new(deep)), Item::PopMask],
            background: None,
            transfer: None,
        };
    }
    assert!(matches!(
        scene::to_vello(&page(deep, false, BlendMode::Normal), 1.0),
        Err(scene::Unsupported::TooComplex)
    ));
}

#[test]
fn nested_mask_drawings_obey_complexity_and_blend_clip_gates() {
    let mut mask = make_mask(MaskKind::Alpha, 255, false);
    mask.items = vec![fill(Rect::new(0.0, 0.0, 10.0, 10.0), [255; 4]); scene::MAX_ITEMS];
    assert!(matches!(
        scene::to_vello(&page(mask, false, BlendMode::Normal), 1.0),
        Err(scene::Unsupported::TooComplex)
    ));
    let mut mask = make_mask(MaskKind::Alpha, 255, true);
    mask.items.insert(
        1,
        Item::PushGroup {
            alpha: 1.0,
            blend_mode: BlendMode::Multiply,
        },
    );
    mask.items.insert(mask.items.len() - 1, Item::PopGroup);
    assert!(matches!(
        scene::to_vello(&page(mask, false, BlendMode::Normal), 1.0),
        Err(scene::Unsupported::BlendClip)
    ));
}
