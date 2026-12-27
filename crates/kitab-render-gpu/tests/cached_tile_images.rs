//! Cached whole-image tile sampling must preserve the crop's pixels and guards.
#![cfg(windows)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use kitab_pdf_scene::{Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint, sampling};
use kitab_render_cpu::native::{SceneOptions, render_scene_region};
use kitab_render_gpu::{GpuRenderer, scene};
use scene::ImagePayloads;
use vello::kurbo::{Affine, Point, Rect, Shape};
use vello::low_level::vello_encoding::Patch;
use vello::peniko::{Blob, ImageData};

// This provider owns stable blobs before the first encode. Counting successful
// lookups makes the pixel tests fail if they accidentally exercise only crops.
type Key = (u32, u32, usize, usize);

struct Payloads {
    blobs: HashMap<Key, Blob<u8>>,
    available: AtomicBool,
    queries: AtomicUsize,
    hits: AtomicUsize,
    creates: AtomicUsize,
}

impl Payloads {
    fn new(page: &PageScene) -> Self {
        fn collect(items: &[Item], blobs: &mut HashMap<Key, Blob<u8>>) {
            for item in items {
                match item {
                    Item::Image {
                        width,
                        height,
                        rgba,
                        ..
                    } => {
                        blobs.insert(key(*width, *height, rgba), Blob::from(rgba.clone()));
                    }
                    Item::PushMask(mask) => collect(&mask.items, blobs),
                    _ => {}
                }
            }
        }
        let mut blobs = HashMap::new();
        collect(&page.items, &mut blobs);
        Self {
            blobs,
            available: AtomicBool::new(false),
            queries: AtomicUsize::new(0),
            hits: AtomicUsize::new(0),
            creates: AtomicUsize::new(0),
        }
    }

    fn enable(&self, enabled: bool) {
        self.available.store(enabled, Ordering::Relaxed);
    }
}

fn key(width: u32, height: u32, rgba: &[u8]) -> Key {
    (width, height, rgba.as_ptr() as usize, rgba.len())
}

impl ImagePayloads for Payloads {
    fn blob(&self, width: u32, height: u32, rgba: &[u8]) -> Blob<u8> {
        self.creates.fetch_add(1, Ordering::Relaxed);
        self.blobs[&key(width, height, rgba)].clone()
    }

    fn cached_blob(&self, width: u32, height: u32, rgba: &[u8]) -> Option<Blob<u8>> {
        self.queries.fetch_add(1, Ordering::Relaxed);
        if !self.available.load(Ordering::Relaxed) {
            return None;
        }
        let blob = self.blobs.get(&key(width, height, rgba))?.clone();
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(blob)
    }
}

const WIDTH: u32 = 128;
const HEIGHT: u32 = 96;

fn colored_pixels() -> Vec<u8> {
    let mut rgba = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let alpha = [0, 64, 160, 255][((x / 16 + y / 12) % 4) as usize];
            let pixel = if alpha == 0 {
                // Hidden saturated colors expose sampling straight alpha before
                // premultiplying: transparent texels must contribute no color.
                if (x + y) % 2 == 0 {
                    [255, 0, 255, 0]
                } else {
                    [0, 255, 255, 0]
                }
            } else {
                [x as u8 * 2, 40 + y as u8 * 2, (x + y) as u8, alpha]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    rgba
}

fn image(matrix: [f32; 6], rgba: Vec<u8>) -> Item {
    Item::Image {
        width: WIDTH,
        height: HEIGHT,
        rgba,
        matrix,
    }
}

fn page(matrix: [f32; 6]) -> PageScene {
    PageScene {
        width: 256.0,
        height: 256.0,
        items: vec![image(matrix, colored_pixels())],
    }
}

fn images(encoded: &vello::Scene) -> Vec<&ImageData> {
    encoded
        .encoding()
        .resources
        .patches
        .iter()
        .filter_map(|patch| match patch {
            Patch::Image { image, .. } => Some(image),
            _ => None,
        })
        .collect()
}

#[test]
fn cached_image_survives_intervening_solid_only_renders() {
    let page = page([1.0, 0.0, 0.0, 1.0, 32.0, 48.0]);
    let payloads = Payloads::new(&page);
    let solid = PageScene {
        width: 256.0,
        height: 256.0,
        items: Vec::new(),
    };
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let first = renderer
        .render_page_with_check_payloads(&page, 1.0, None, &|| true, Some(&payloads))
        .unwrap();
    let reference = renderer.read_pixels(&first).unwrap();
    for _ in 0..4 {
        let empty = renderer.render_page(&solid, 1.0).unwrap();
        let blank = renderer.read_pixels(&empty).unwrap();
        assert_ne!(
            reference, blank,
            "the reference must contain visible image ink"
        );
        let next = renderer
            .render_page_with_check_payloads(&page, 1.0, None, &|| true, Some(&payloads))
            .unwrap();
        assert!(
            renderer.read_pixels(&next).unwrap() == reference,
            "a solid-only request must not erase cached image pixels"
        );
    }
}

#[test]
fn a_cached_tile_keeps_the_original_blob_and_a_miss_keeps_a_small_crop() {
    let page = page([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let payloads = Payloads::new(&page);
    let bounds = page.item_bounds();
    let tile = Rect::new(20.25, 20.5, 38.75, 43.25);
    let encode = || {
        scene::to_vello_tile_culled_payloads(
            &page,
            Affine::IDENTITY,
            tile,
            &bounds,
            Some(&payloads),
        )
        .unwrap()
    };
    payloads.enable(true);
    let warm = encode();
    let warm_images = images(&warm);
    assert_eq!(warm_images.len(), 1);
    assert_eq!(
        (warm_images[0].width, warm_images[0].height),
        (WIDTH, HEIGHT)
    );
    assert_eq!(
        warm_images[0].data.id(),
        payloads.blobs.values().next().unwrap().id(),
        "a hit must preserve the atlas identity of the original full resource"
    );
    assert_eq!(payloads.hits.load(Ordering::Relaxed), 1);
    assert_eq!(payloads.creates.load(Ordering::Relaxed), 0);

    payloads.enable(false);
    let cold = encode();
    let cold_images = images(&cold);
    assert_eq!(cold_images.len(), 1);
    assert!(cold_images[0].width < WIDTH && cold_images[0].height < HEIGHT);
    assert_ne!(cold_images[0].data.id(), warm_images[0].data.id());
    assert_eq!(payloads.queries.load(Ordering::Relaxed), 2);
    assert_eq!(payloads.hits.load(Ordering::Relaxed), 1);
    assert_eq!(
        payloads.creates.load(Ordering::Relaxed),
        0,
        "a cold tile must not create a whole-image blob to probe the cache"
    );
}

#[test]
fn empty_short_and_oversized_sources_preserve_crop_validation_before_lookup() {
    let mut short = page([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    if let Item::Image { rgba, .. } = &mut short.items[0] {
        rgba.truncate(4);
    }
    let oversized = PageScene {
        width: 8193.0,
        height: 32.0,
        items: vec![Item::Image {
            width: 8193,
            height: 32,
            rgba: [190, 25, 50, 255].repeat(8193 * 32),
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        }],
    };
    let ordinary = page([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    for (page, tile, rejected, image_count) in [
        (&short, Rect::new(4.0, 4.0, 20.0, 20.0), true, 0),
        // Unknown bounds ensure an empty source crop is tested, rather than
        // allowing item-bounds culling to skip standalone_image entirely.
        (&ordinary, Rect::new(500.0, 500.0, 520.0, 520.0), false, 0),
        (&oversized, Rect::new(0.0, 0.0, 32.0, 32.0), false, 1),
        (&oversized, Rect::new(0.0, 0.0, 8193.0, 32.0), true, 0),
    ] {
        let payloads = Payloads::new(page);
        payloads.enable(true);
        let encoded = scene::to_vello_tile_culled_payloads(
            page,
            Affine::IDENTITY,
            tile,
            &[None],
            Some(&payloads),
        );
        if rejected {
            assert!(matches!(encoded, Err(scene::Unsupported::ImageAtlas)));
        } else {
            let encoded = encoded.unwrap();
            assert_eq!(images(&encoded).len(), image_count);
            for image in images(&encoded) {
                assert!(image.width <= 8192 && image.height <= 8192);
            }
        }
        assert_eq!(
            payloads.queries.load(Ordering::Relaxed),
            0,
            "empty/invalid crops and sources over the atlas edge must not query a full resource"
        );
        assert_eq!(payloads.creates.load(Ordering::Relaxed), 0);
    }
}

fn affine(matrix: [f32; 6]) -> Affine {
    Affine::new(matrix.map(f64::from))
}

fn gpu_tile(
    renderer: &mut GpuRenderer,
    page: &PageScene,
    payloads: &Payloads,
    scale: f64,
    origin: (u32, u32),
    size: (u32, u32),
) -> Vec<u8> {
    // The None-bounds API intentionally has no payload source. These tests must
    // go through the same Some(bounds) entry as the production engine.
    let bounds = page.item_bounds();
    let rendered = renderer
        .render_tile_with_check_payloads(
            page,
            scale,
            origin,
            size,
            Some(&bounds),
            &|| true,
            Some(payloads),
        )
        .expect("GPU tile");
    renderer.read_pixels(&rendered).expect("tile readback")
}

fn assert_same_gpu_pixels(legacy: &[u8], reused: &[u8], label: &str) {
    assert_eq!(legacy.len(), reused.len());
    let mut maximum = 0;
    let mut changed = 0;
    for (index, (a, b)) in legacy.iter().zip(reused).enumerate() {
        let delta = a.abs_diff(*b);
        maximum = maximum.max(delta);
        changed += usize::from(delta != 0);
        // Both outputs are composited onto the same opaque white page. A changed
        // alpha is not a sampling-rounding allowance.
        if index % 4 == 3 {
            assert_eq!(*a, *b, "{label}: alpha changed at byte {index}");
            assert_eq!(*b, 255, "{label}: output must stay opaque");
        }
        // Crop vs original uses a differently translated f32 inverse brush
        // transform. Allow one final UNORM rounding level, never sparse large
        // errors hidden by an image-wide average.
        assert!(
            delta <= 1,
            "{label}: byte {index} differs by {delta}: {a} -> {b}"
        );
    }
    eprintln!("{label}: GPU max delta={maximum}, changed channels={changed}");
}

#[allow(clippy::too_many_arguments)]
fn assert_cpu_interior(
    page: &PageScene,
    actual: &[u8],
    matrix: [f32; 6],
    scale: f64,
    origin: (u32, u32),
    size: (u32, u32),
    max_delta: u8,
    label: &str,
) {
    let reference = render_scene_region(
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
    let expected = reference.data_as_u8_slice();
    assert_eq!(actual.len(), expected.len());
    let inverse = affine(matrix).inverse();
    let mut tested = 0;
    let mut ink = 0;
    let mut maximum = 0;
    for y in 0..size.1 {
        for x in 0..size.0 {
            let point = inverse
                * Point::new(
                    (f64::from(origin.0 + x) + 0.5) / scale,
                    (f64::from(origin.1 + y) + 0.5) / scale,
                );
            // CPU and GPU use different edge AA rasterizers. Check *every*
            // texture sample at least two source texels inside geometry. The
            // exact GPU-vs-GPU oracle above still covers all geometry edges.
            if point.x >= 2.0
                && point.y >= 2.0
                && point.x < f64::from(WIDTH) - 2.0
                && point.y < f64::from(HEIGHT) - 2.0
            {
                tested += 1;
                let at = ((y * size.0 + x) * 4) as usize;
                ink += usize::from(expected[at..at + 3].iter().any(|value| *value < 240));
                for channel in 0..4 {
                    let delta = actual[at + channel].abs_diff(expected[at + channel]);
                    maximum = maximum.max(delta);
                    assert!(
                        delta <= max_delta,
                        "{label}: CPU interior ({x},{y}) channel {channel} delta={delta}, GPU {:?}, CPU {:?}",
                        &actual[at..at + 4],
                        &expected[at..at + 4]
                    );
                }
            }
        }
    }
    assert!(
        tested >= 100,
        "{label}: only {tested} interior pixels compared"
    );
    assert!(ink >= 25, "{label}: only {ink} visible reference pixels");
    eprintln!("{label}: CPU interior pixels={tested}, max delta={maximum}");
}

#[test]
fn cached_color_alpha_tiles_preserve_sampling_affines_and_true_image_edges() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    // Binary-representable fractional transforms exercise the crop translation
    // without deliberately parking Low-quality samples on an unstable boundary.
    let transforms = [
        [1.25, 0.0, 0.0, 0.875, 10.375, 8.625],
        [0.0, 1.25, -1.125, 0.0, 150.375, 9.625],
        [1.0, 0.25, 0.375, 1.0, 12.375, 11.625],
        [-1.0, 0.125, 0.25, 1.125, 182.375, 10.625],
    ];
    for nearest in [false, true] {
        sampling::with_nearest(nearest, || {
            for (matrix_index, matrix) in transforms.into_iter().enumerate() {
                let page = page(matrix);
                let payloads = Payloads::new(&page);
                for scale in [1.0, 1.3125] {
                    for (edge_index, source) in [
                        (0.0, 0.0),
                        (f64::from(WIDTH) / 2.0, f64::from(HEIGHT) / 2.0),
                        (f64::from(WIDTH) - 1.0, f64::from(HEIGHT) - 1.0),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let center = affine(matrix) * Point::new(source.0, source.1);
                        let size = (40, 36);
                        let origin = (
                            (center.x * scale - f64::from(size.0) / 2.0)
                                .max(0.0)
                                .floor() as u32,
                            (center.y * scale - f64::from(size.1) / 2.0)
                                .max(0.0)
                                .floor() as u32,
                        );
                        let label = format!(
                            "nearest={nearest}/matrix={matrix_index}/scale={scale}/edge={edge_index}"
                        );
                        payloads.enable(false);
                        let legacy = gpu_tile(&mut renderer, &page, &payloads, scale, origin, size);
                        let before = payloads.hits.load(Ordering::Relaxed);
                        payloads.enable(true);
                        let reused = gpu_tile(&mut renderer, &page, &payloads, scale, origin, size);
                        assert_eq!(
                            payloads.hits.load(Ordering::Relaxed) - before,
                            1,
                            "{label}: cached branch not exercised"
                        );
                        assert_eq!(
                            payloads.creates.load(Ordering::Relaxed),
                            0,
                            "{label}: unexpected whole-image creation"
                        );
                        assert_same_gpu_pixels(&legacy, &reused, &label);
                        // CPU premultiplies each u8 texel before filtering; GPU
                        // filters floating-point premultiplied values. Two
                        // quantizations plus final UNORM can differ by <=3.
                        assert_cpu_interior(&page, &reused, matrix, scale, origin, size, 3, &label);
                        renderer.release_textures();
                    }
                }
            }
        });
    }
}

fn masked_page(matrix: [f32; 6]) -> PageScene {
    let gray: Vec<_> = (0..HEIGHT)
        .flat_map(|y| {
            (0..WIDTH).flat_map(move |x| {
                let gray = (30 + x + y) as u8;
                [gray, gray, gray, 255]
            })
        })
        .collect();
    let nested_luminosity = MaskScene {
        kind: MaskKind::Luminosity,
        background: Some(Color::from_rgba8(64, 64, 64, 255)),
        transfer: None,
        items: vec![image(matrix, gray)],
    };
    let outer_alpha = MaskScene {
        kind: MaskKind::Alpha,
        background: None,
        transfer: None,
        items: vec![
            Item::PushMask(Box::new(nested_luminosity)),
            image(matrix, colored_pixels()),
            Item::PopMask,
        ],
    };
    PageScene {
        width: 256.0,
        height: 256.0,
        items: vec![
            Item::Fill {
                path: Rect::new(0.0, 0.0, 256.0, 256.0).to_path(0.1),
                paint: Paint::Solid(Color::from_rgba8(45, 90, 135, 255)),
                rule: FillRule::NonZero,
            },
            Item::PushMask(Box::new(outer_alpha)),
            image(matrix, colored_pixels()),
            Item::PopMask,
        ],
    }
}

#[test]
fn cached_images_inside_nested_alpha_and_gray_luminosity_masks_keep_the_backdrop() {
    let mut renderer = GpuRenderer::new().expect("Direct3D 12 adapter");
    let matrix = [1.0, 0.25, 0.375, 1.0, 12.375, 11.625];
    let page = masked_page(matrix);
    let payloads = Payloads::new(&page);
    assert_eq!(
        payloads.blobs.len(),
        3,
        "source, alpha content and nested gray content"
    );
    for nearest in [false, true] {
        sampling::with_nearest(nearest, || {
            for (scale, origin) in [(1.0, (35, 32)), (1.3125, (45, 42))] {
                let size = (52, 44);
                let label = format!("nested masks/nearest={nearest}/scale={scale}");
                payloads.enable(false);
                let legacy = gpu_tile(&mut renderer, &page, &payloads, scale, origin, size);
                let before = payloads.hits.load(Ordering::Relaxed);
                payloads.enable(true);
                let reused = gpu_tile(&mut renderer, &page, &payloads, scale, origin, size);
                assert_eq!(
                    payloads.hits.load(Ordering::Relaxed) - before,
                    3,
                    "{label}: all nested image lookups must hit"
                );
                assert_eq!(payloads.creates.load(Ordering::Relaxed), 0);
                assert_same_gpu_pixels(&legacy, &reused, &label);
                // Source and two masks add two u8 coverage/composite roundings
                // beyond the unmasked allowance; still bound every interior
                // channel, rather than averaging away a wrong mask or backdrop.
                assert_cpu_interior(&page, &reused, matrix, scale, origin, size, 5, &label);
                renderer.release_textures();
            }
        });
    }
}
