//! Regression coverage for deep-zoom GPU image residency, source crops and clips.
#![cfg(windows)]

use kitab_pdf_scene::{Color, FillRule, Item, PageScene, Paint};
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_render_gpu::{GpuRenderer, scene};
use vello::kurbo::{Affine, BezPath, Circle, Rect, Shape};

fn image_page(width: u32, height: u32) -> PageScene {
    PageScene {
        width: width as f32,
        height: height as f32,
        items: vec![Item::Image {
            width,
            height,
            rgba: [190, 25, 50, 255].repeat((width * height) as usize),
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        }],
    }
}

#[test]
fn consecutive_tiles_keep_the_same_large_image() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    // Only one full image of this size fits in Vello's 8192-square atlas.
    let page = image_page(4097, 4097);
    let mut centers = Vec::new();
    for index in 0..4 {
        let tile = renderer
            .render_tile(&page, 1.0, (index * 64, 0), (64, 64), None)
            .expect("GPU tile");
        let pixels = renderer.read_pixels(&tile).expect("tile readback");
        let offset = (32 * 64 + 32) * 4;
        centers.push(pixels[offset..offset + 4].to_vec());
    }
    eprintln!("consecutive large image centers: {centers:?}");
    assert!(
        centers.iter().all(|pixel| pixel == &[190, 25, 50, 255]),
        "large image disappeared between tile renders: {centers:?}"
    );
}

#[test]
fn oversized_source_image_has_visible_tiles_and_rejects_an_oversized_upload() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let page = image_page(8193, 32);
    let tile = renderer
        .render_tile(&page, 1.0, (0, 0), (32, 32), None)
        .expect("the source crop fits the image atlas");
    let pixels = renderer.read_pixels(&tile).expect("tile readback");
    let offset = (16 * 32 + 16) * 4;
    assert_eq!(&pixels[offset..offset + 4], &[190, 25, 50, 255]);

    assert!(matches!(
        scene::to_vello(&page, 1.0),
        Err(scene::Unsupported::ImageAtlas)
    ));
    // A tile that still needs the entire oversized source must fail explicitly.
    assert!(matches!(
        scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(0.0, 0.0, 8193.0, 32.0)),
        Err(scene::Unsupported::ImageAtlas)
    ));
}

#[test]
fn oversized_image_paints_are_rejected_for_whole_pages_and_tiles() {
    for (width, height) in [(8193, 2), (2, 8193)] {
        let page = PageScene {
            width: 64.0,
            height: 64.0,
            items: vec![Item::Fill {
                path: Rect::new(0.0, 0.0, 64.0, 64.0).to_path(0.1),
                paint: Paint::Image {
                    width,
                    height,
                    rgba: [30, 30, 30, 255].repeat((width * height) as usize),
                    matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                },
                rule: FillRule::NonZero,
            }],
        };
        assert!(matches!(
            scene::to_vello(&page, 1.0),
            Err(scene::Unsupported::ImageAtlas)
        ));
        assert!(matches!(
            scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(8.0, 8.0, 40.0, 40.0)),
            Err(scene::Unsupported::ImageAtlas)
        ));
    }
}

fn compare_tile_to_cpu(
    renderer: &mut GpuRenderer,
    page: &PageScene,
    scale: f64,
    origin: (u32, u32),
    size: (u32, u32),
) -> Vec<u8> {
    let bounds = page.item_bounds();
    let image = renderer
        .render_tile(page, scale, origin, size, Some(&bounds))
        .expect("GPU tile");
    let gpu = renderer.read_pixels(&image).expect("tile readback");
    let cpu = render_scene_region(
        page,
        &SceneOptions {
            scale,
            white_background: true,
        },
        (
            f64::from(origin.0) / scale,
            f64::from(origin.1) / scale,
            f64::from(origin.0 + size.0) / scale,
            f64::from(origin.1 + size.1) / scale,
        ),
    );
    assert_eq!(gpu.len(), cpu.data_as_u8_slice().len());
    let mut sum = 0u64;
    let mut over_32 = 0usize;
    for (gpu, cpu) in gpu
        .chunks_exact(4)
        .zip(cpu.data_as_u8_slice().chunks_exact(4))
    {
        let mut maximum = 0;
        for channel in 0..3 {
            let difference = gpu[channel].abs_diff(cpu[channel]);
            sum += u64::from(difference);
            maximum = maximum.max(difference);
        }
        over_32 += usize::from(maximum > 32);
    }
    let pixels = (size.0 * size.1) as f64;
    let mean = sum as f64 / (pixels * 3.0);
    let fraction = over_32 as f64 / pixels;
    eprintln!(
        "tile {origin:?} scale={scale}: mean={mean:.4}, over32={:.3}%",
        fraction * 100.0
    );
    assert!(
        mean < 1.5,
        "tile placement or sampling differs from CPU: mean={mean}"
    );
    assert!(
        fraction < 0.02,
        "tile differs from CPU on {:.3}% of pixels",
        fraction * 100.0
    );
    gpu
}

#[test]
fn rotated_sheared_and_reflected_image_tiles_match_the_uncropped_cpu() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let (width, height) = (160u32, 128u32);
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            // A spatially varying, opaque gray image tests both source offsets
            // and bilinear sampling without channel-order ambiguity.
            let value = (30 + x / 2 + y / 3) as u8;
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
    }
    let transforms = [
        [0.0, 1.25, -1.25, 0.0, 180.25, 20.5],
        [1.0, 0.3, 0.45, 0.9, 12.25, 10.5],
        [-1.0, 0.2, 0.15, 1.0, 190.5, 15.25],
    ];
    for matrix in transforms {
        let page = PageScene {
            width: 256.0,
            height: 256.0,
            items: vec![Item::Image {
                width,
                height,
                rgba: rgba.clone(),
                matrix,
            }],
        };
        for (scale, origins) in [
            (1.0, [(14, 14), (80, 70), (145, 130)]),
            (1.25, [(20, 20), (100, 90), (200, 165)]),
        ] {
            for origin in origins {
                compare_tile_to_cpu(&mut renderer, &page, scale, origin, (48, 40));
            }
        }
    }
}

fn clipped_page(clip: BezPath) -> PageScene {
    PageScene {
        width: 160.0,
        height: 160.0,
        items: vec![
            Item::PushClip {
                path: clip,
                rule: FillRule::NonZero,
            },
            Item::Fill {
                path: Rect::new(0.0, 0.0, 160.0, 160.0).to_path(0.1),
                paint: Paint::Solid(Color::BLACK),
                rule: FillRule::NonZero,
            },
            Item::PopClip,
        ],
    }
}

#[test]
fn non_rectangular_clips_keep_their_pixels_inside_their_bounding_boxes() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let circle = clipped_page(Circle::new((80.0, 80.0), 70.0).to_path(0.01));
    let gpu = compare_tile_to_cpu(&mut renderer, &circle, 1.0, (14, 14), (40, 40));
    assert_eq!(&gpu[..4], &[255, 255, 255, 255], "outside the circle");
    let inside = (35 * 40 + 35) * 4;
    assert_eq!(
        &gpu[inside..inside + 4],
        &[0, 0, 0, 255],
        "inside the circle"
    );

    let mut concave = BezPath::new();
    concave.move_to((10.0, 10.0));
    for point in [
        (150.0, 10.0),
        (150.0, 45.0),
        (45.0, 45.0),
        (45.0, 150.0),
        (10.0, 150.0),
    ] {
        concave.line_to(point);
    }
    concave.close_path();
    let mut ring = Rect::new(10.0, 10.0, 150.0, 150.0).to_path(0.1);
    // Reverse the inner contour to make a hole under the nonzero fill rule.
    ring.move_to((50.0, 50.0));
    ring.line_to((50.0, 110.0));
    ring.line_to((110.0, 110.0));
    ring.line_to((110.0, 50.0));
    ring.close_path();
    for clip in [concave, ring] {
        let page = clipped_page(clip);
        let gpu = compare_tile_to_cpu(&mut renderer, &page, 1.0, (64, 64), (32, 32));
        assert!(
            gpu.chunks_exact(4)
                .all(|pixel| pixel == [255, 255, 255, 255])
        );
    }
}

#[test]
fn rectangular_clip_hoisting_remains_available() {
    let page = clipped_page(Rect::new(10.0, 10.0, 150.0, 150.0).to_path(0.1));
    assert_eq!(
        scene::kept_items(&page, Rect::new(40.0, 40.0, 80.0, 80.0)),
        (1, 0)
    );
}
