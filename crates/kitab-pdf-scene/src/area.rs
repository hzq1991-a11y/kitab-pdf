//! Area prefiltering shared by CPU and GPU render requests.
use crate::{Item, PageScene, Paint};
use rayon::prelude::*;
use std::sync::Arc;

/// Prepare an Area level, retaining the original allocation when no image needs
/// reduction. Source identity lets renderers reuse prepared image resources.
/// Image paints and nested soft masks follow the same predicate as filtering.
/// `KITAB_PDF_AREA_SOURCE_REUSE=0` restores the owned preparation for A/B probes.
pub fn area_scene_shared_with_check(
    page: &Arc<PageScene>,
    scale: f64,
    check: &(dyn Fn() -> bool + Sync),
) -> Option<Arc<PageScene>> {
    fn needs_filter(items: &[Item], scale: f64, check: &(dyn Fn() -> bool + Sync)) -> Option<bool> {
        for item in items {
            if !check() {
                return None;
            }
            let needed = match item {
                Item::Image {
                    width,
                    height,
                    rgba,
                    matrix,
                } => filter_target(*width, *height, rgba.len(), *matrix, scale).is_some(),
                Item::Fill { paint, .. }
                | Item::Stroke { paint, .. }
                | Item::Glyph { paint, .. } => {
                    if let Paint::Image {
                        width,
                        height,
                        rgba,
                        matrix,
                    } = paint
                    {
                        filter_target(*width, *height, rgba.len(), *matrix, scale).is_some()
                    } else {
                        false
                    }
                }
                Item::PushMask(mask) => needs_filter(&mask.items, scale, check)?,
                _ => false,
            };
            if needed {
                return Some(true);
            }
        }
        Some(false)
    }
    if !check() {
        return None;
    }
    if std::env::var("KITAB_PDF_AREA_SOURCE_REUSE").is_ok_and(|value| value == "0")
        || needs_filter(&page.items, scale, check)?
    {
        area_scene_with_check(page, scale, check).map(Arc::new)
    } else {
        check().then(|| Arc::clone(page))
    }
}

/// Build one selected image level before tile clipping, keeping a common source
/// grid and halo for all tiles. Sheared/non-uniform images retain bilinear sampling.
/// Filtering reads source pixels directly, retaining only the selected output level.
pub fn area_scene(page: &PageScene, scale: f64) -> PageScene {
    area_scene_with_check(page, scale, &|| true)
        .expect("an unconditional Area preparation cannot be cancelled")
}

/// Prepare one common source grid for every tile, stopping without publishing a
/// partial scene when the request expires. The predicate may run concurrently on
/// bitmap workers, must be fast, and must not re-enter the caller's cache locks.
pub fn area_scene_with_check(
    page: &PageScene,
    scale: f64,
    check: &(dyn Fn() -> bool + Sync),
) -> Option<PageScene> {
    if !check() {
        return None;
    }
    let items = page
        .items
        .iter()
        .map(|item| filter_item(item, scale, check))
        .collect::<Option<Vec<_>>>()?;
    check().then_some(PageScene {
        width: page.width,
        height: page.height,
        items,
    })
}

fn image(
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
    scale: f64,
    check: &(dyn Fn() -> bool + Sync),
) -> Option<(u32, u32, Vec<u8>, [f32; 6])> {
    Some(
        filtered_image_with_check(width, height, rgba, matrix, scale, check)
            .ok()?
            .unwrap_or_else(|| (width, height, rgba.to_vec(), matrix)),
    )
}

fn paint(paint: &Paint, scale: f64, check: &(dyn Fn() -> bool + Sync)) -> Option<Paint> {
    if let Paint::Image {
        width,
        height,
        rgba,
        matrix,
    } = paint
    {
        let (width, height, rgba, matrix) = image(*width, *height, rgba, *matrix, scale, check)?;
        Some(Paint::Image {
            width,
            height,
            rgba,
            matrix,
        })
    } else {
        Some(paint.clone())
    }
}

fn filter_item(item: &Item, scale: f64, check: &(dyn Fn() -> bool + Sync)) -> Option<Item> {
    if !check() {
        return None;
    }
    Some(match item {
        Item::Image {
            width,
            height,
            rgba,
            matrix,
        } => {
            let (width, height, rgba, matrix) =
                image(*width, *height, rgba, *matrix, scale, check)?;
            Item::Image {
                width,
                height,
                rgba,
                matrix,
            }
        }
        Item::Fill {
            path,
            paint: source,
            rule,
        } => Item::Fill {
            path: path.clone(),
            paint: paint(source, scale, check)?,
            rule: *rule,
        },
        Item::Stroke {
            path,
            paint: source,
            stroke,
            transform,
        } => Item::Stroke {
            path: path.clone(),
            paint: paint(source, scale, check)?,
            stroke: stroke.clone(),
            transform: *transform,
        },
        Item::Glyph {
            outline,
            transform,
            paint: source,
        } => Item::Glyph {
            outline: outline.clone(),
            transform: *transform,
            paint: paint(source, scale, check)?,
        },
        Item::PushMask(mask) => Item::PushMask(Box::new(crate::MaskScene {
            kind: mask.kind,
            items: mask
                .items
                .iter()
                .map(|item| filter_item(item, scale, check))
                .collect::<Option<Vec<_>>>()?,
            background: mask.background,
            transfer: mask.transfer.clone(),
        })),
        _ => item.clone(),
    })
}

#[cfg(test)]
fn filter_image(
    width: &mut u32,
    height: &mut u32,
    rgba: &mut Vec<u8>,
    matrix: &mut [f32; 6],
    scale: f64,
) {
    if let Some((w, h, pixels, transform)) = filtered_image(*width, *height, rgba, *matrix, scale) {
        *width = w;
        *height = h;
        *rgba = pixels;
        *matrix = transform;
    }
}

#[cfg(test)]
fn filtered_image(
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
    scale: f64,
) -> Option<(u32, u32, Vec<u8>, [f32; 6])> {
    filtered_image_with_check(width, height, rgba, matrix, scale, &|| true)
        .expect("an unconditional Area preparation cannot be cancelled")
}

// The preflight and the actual filter must agree on every no-op boundary.
fn filter_target(
    width: u32,
    height: u32,
    rgba_len: usize,
    matrix: [f32; 6],
    scale: f64,
) -> Option<(u32, u32)> {
    if matrix.iter().any(|value| !value.is_finite()) || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    // Source pixels map to the page through the matrix, so a scanner that stores a
    // page sideways (matrix `[0, s, -s, 0, …]`) is the common case, not an exotic
    // one. Area averaging stays defined whenever the linear part is a similarity
    // (rotation with one uniform scale); shear or a non-uniform scale keeps
    // bilinear. For a rotation by a multiple of 90° the device pixel grid is still
    // axis-aligned in source space, and other angles average a close-enough box.
    let (a, b, c, d) = (
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
    );
    let sx = a.hypot(b);
    let sy = c.hypot(d);
    if sx <= 0.0 || sy <= 0.0 {
        return None;
    }
    let orthogonal = (a * c + b * d).abs() <= 1e-3 * sx * sy;
    let uniform = (sx - sy).abs() <= 1e-3 * sx.max(sy);
    if !orthogonal || !uniform {
        return None;
    }
    let device_scale = sx * scale;
    if width == 0 || height == 0 || device_scale >= 1.0 {
        return None;
    }
    let target_w = (f64::from(width) * device_scale).ceil().max(1.0) as u32;
    let target_h = (f64::from(height) * device_scale).ceil().max(1.0) as u32;
    if target_w >= width && target_h >= height {
        return None;
    }
    let source_len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (rgba_len == source_len).then_some((target_w, target_h))
}

// `Ok(None)` preserves the original image; `Err(())` cancels the entire scene.
fn filtered_image_with_check(
    width: u32,
    height: u32,
    rgba: &[u8],
    mut matrix: [f32; 6],
    scale: f64,
    check: &(dyn Fn() -> bool + Sync),
) -> Result<Option<(u32, u32, Vec<u8>, [f32; 6])>, ()> {
    if !check() {
        return Err(());
    }
    let Some((target_w, target_h)) = filter_target(width, height, rgba.len(), matrix, scale) else {
        return Ok(None);
    };
    let source_w = width;
    let source_h = height;
    let rx = f64::from(source_w) / f64::from(target_w);
    let ry = f64::from(source_h) / f64::from(target_h);
    // Read at each image so a diagnostic can alternate paths in one process.
    let pixels = if std::env::var("KITAB_PDF_AREA_LEGACY").is_ok_and(|value| value == "1") {
        legacy_pixels(rgba, source_w, source_h, target_w, target_h, check)?
    } else {
        filtered_pixels(
            rgba,
            source_w,
            source_h,
            target_w,
            target_h,
            crate::bitmap::pool_for_bitmap(source_w, source_h),
            check,
        )?
    };
    // Keep the source rectangle, including rotated images, exactly as before.
    matrix[0] = (f64::from(matrix[0]) * rx) as f32;
    matrix[1] = (f64::from(matrix[1]) * rx) as f32;
    matrix[2] = (f64::from(matrix[2]) * ry) as f32;
    matrix[3] = (f64::from(matrix[3]) * ry) as f32;
    Ok(Some((target_w, target_h, pixels, matrix)))
}

/// Original scalar algorithm, deliberately independent of the optimized weights
/// and row kernel. Also retained in release builds for same-binary A/B probes.
fn legacy_pixels(
    rgba: &[u8],
    source_w: u32,
    source_h: u32,
    target_w: u32,
    target_h: u32,
    check: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, ()> {
    let rx = f64::from(source_w) / f64::from(target_w);
    let ry = f64::from(source_h) / f64::from(target_h);
    let mut pixels = vec![0; target_w as usize * target_h as usize * 4];
    for y in 0..target_h {
        if !check() {
            return Err(());
        }
        let (top, bottom) = (f64::from(y) * ry, f64::from(y + 1) * ry);
        for x in 0..target_w {
            let (left, right) = (f64::from(x) * rx, f64::from(x + 1) * rx);
            let mut sum = [0.0; 4];
            for iy in top.floor() as u32..(bottom.ceil() as u32).min(source_h) {
                let wy = (bottom.min(f64::from(iy + 1)) - top.max(f64::from(iy))).max(0.0);
                for ix in left.floor() as u32..(right.ceil() as u32).min(source_w) {
                    let weight =
                        wy * (right.min(f64::from(ix + 1)) - left.max(f64::from(ix))).max(0.0);
                    let offset = (iy as usize * source_w as usize + ix as usize) * 4;
                    let alpha = f64::from(rgba[offset + 3]);
                    sum[3] += alpha * weight;
                    for c in 0..3 {
                        sum[c] += f64::from(rgba[offset + c]) * alpha * weight;
                    }
                }
            }
            let offset = (y as usize * target_w as usize + x as usize) * 4;
            for c in 0..3 {
                pixels[offset + c] = if sum[3] > 0.0 {
                    (sum[c] / sum[3]).round() as u8
                } else {
                    0
                };
            }
            pixels[offset + 3] = (sum[3] / (rx * ry)).round() as u8;
        }
    }
    if !check() {
        return Err(());
    }
    Ok(pixels)
}

struct HorizontalSpan {
    source_start: u32,
    weights_start: usize,
    weights_end: usize,
}

fn filtered_pixels(
    rgba: &[u8],
    source_w: u32,
    source_h: u32,
    target_w: u32,
    target_h: u32,
    pool: Option<&rayon::ThreadPool>,
    check: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<u8>, ()> {
    let rx = f64::from(source_w) / f64::from(target_w);
    let ry = f64::from(source_h) / f64::from(target_h);
    let mut spans = Vec::with_capacity(target_w as usize);
    let mut weights = Vec::new();
    for x in 0..target_w {
        if !check() {
            return Err(());
        }
        let (left, right) = (f64::from(x) * rx, f64::from(x + 1) * rx);
        let source_start = left.floor() as u32;
        let weights_start = weights.len();
        for ix in source_start..(right.ceil() as u32).min(source_w) {
            weights.push((right.min(f64::from(ix + 1)) - left.max(f64::from(ix))).max(0.0));
        }
        spans.push(HorizontalSpan {
            source_start,
            weights_start,
            weights_end: weights.len(),
        });
    }
    let stride = target_w as usize * 4;
    let mut pixels = vec![0; stride * target_h as usize];
    let row = |(y, output): (usize, &mut [u8])| -> Result<(), ()> {
        if !check() {
            return Err(());
        }
        let y = y as u32;
        let (top, bottom) = (f64::from(y) * ry, f64::from(y + 1) * ry);
        for (pixel, span) in output.chunks_exact_mut(4).zip(&spans) {
            let mut sum = [0.0; 4];
            // Preserve iy -> ix -> channel traversal and each f64 operation.
            // In particular do not reassociate alpha * weight or use mul_add.
            for iy in top.floor() as u32..(bottom.ceil() as u32).min(source_h) {
                let wy = (bottom.min(f64::from(iy + 1)) - top.max(f64::from(iy))).max(0.0);
                for (dx, wx) in weights[span.weights_start..span.weights_end]
                    .iter()
                    .enumerate()
                {
                    let ix = span.source_start as usize + dx;
                    let weight = wy * *wx;
                    let offset = (iy as usize * source_w as usize + ix) * 4;
                    let alpha = f64::from(rgba[offset + 3]);
                    sum[3] += alpha * weight;
                    for c in 0..3 {
                        sum[c] += f64::from(rgba[offset + c]) * alpha * weight;
                    }
                }
            }
            for c in 0..3 {
                pixel[c] = if sum[3] > 0.0 {
                    (sum[c] / sum[3]).round() as u8
                } else {
                    0
                };
            }
            pixel[3] = (sum[3] / (rx * ry)).round() as u8;
        }
        Ok(())
    };
    if let Some(pool) = pool {
        pool.install(|| pixels.par_chunks_mut(stride).enumerate().try_for_each(row))?;
    } else {
        pixels.chunks_mut(stride).enumerate().try_for_each(row)?;
    }
    // try_for_each joins workers before returning. Never expose a partly filled
    // allocation, including cancellation arriving during the final output row.
    if !check() {
        return Err(());
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn shared_scene_retains_source_for_every_noop_boundary() {
        let identity = [1., 0., 0., 1., 0., 0.];
        let mut invalid = identity;
        invalid[4] = f32::NAN;
        for (width, height, len, matrix, scale) in [
            (8, 8, 256, identity, 1.),
            (8, 8, 256, identity, 16.),
            (8, 8, 256, identity, 0.),
            (8, 8, 256, identity, -1.),
            (8, 8, 256, identity, f64::NAN),
            (8, 8, 256, identity, f64::INFINITY),
            (8, 8, 256, invalid, 0.5),
            (8, 8, 256, [1., 0., 0.5, 1., 0., 0.], 0.5),
            (8, 8, 256, [1., 0., 0., 2., 0., 0.], 0.5),
            (8, 8, 256, [0.; 6], 0.5),
            (0, 8, 0, identity, 0.5),
            (8, 0, 0, identity, 0.5),
            (1, 1, 4, identity, 0.5), // ceil leaves both axes unchanged
            (8, 8, 255, identity, 0.5),
            (u32::MAX, u32::MAX, 0, identity, 0.5),
        ] {
            let page = Arc::new(PageScene {
                width: 8.,
                height: 8.,
                items: vec![Item::Image {
                    width,
                    height,
                    rgba: vec![127; len],
                    matrix,
                }],
            });
            let result = area_scene_shared_with_check(&page, scale, &|| true).unwrap();
            assert!(
                Arc::ptr_eq(&page, &result),
                "{width}x{height} matrix={matrix:?} scale={scale}"
            );
        }
    }

    #[test]
    fn shared_scene_finds_reductions_in_every_paint_and_nested_mask() {
        use kurbo::{Affine, BezPath, Stroke};
        let make_image = || Item::Image {
            width: 8,
            height: 8,
            rgba: vec![127; 256],
            matrix: [1., 0., 0., 1., 0., 0.],
        };
        let make_paint = || Paint::Image {
            width: 8,
            height: 8,
            rgba: vec![127; 256],
            matrix: [0., 1., -1., 0., 8., 0.],
        };
        let mask = |items| {
            Item::PushMask(Box::new(crate::MaskScene {
                kind: crate::MaskKind::Alpha,
                items,
                background: None,
                transfer: None,
            }))
        };
        for item in [
            make_image(),
            Item::Fill {
                path: BezPath::new(),
                paint: make_paint(),
                rule: crate::FillRule::NonZero,
            },
            Item::Stroke {
                path: BezPath::new(),
                paint: make_paint(),
                stroke: Stroke::new(1.),
                transform: Affine::IDENTITY,
            },
            Item::Glyph {
                outline: std::sync::Arc::new(BezPath::new()),
                transform: Affine::IDENTITY,
                paint: make_paint(),
            },
            mask(vec![mask(vec![make_image()])]),
        ] {
            // The first image is already magnified; a later image must still trigger filtering.
            let mut unchanged = make_image();
            if let Item::Image { matrix, .. } = &mut unchanged {
                *matrix = [4., 0., 0., 4., 0., 0.];
            }
            let page = Arc::new(PageScene {
                width: 8.,
                height: 8.,
                items: vec![unchanged, item],
            });
            let expected = area_scene(&page, 0.5);
            let actual = area_scene_shared_with_check(&page, 0.5, &|| true).unwrap();
            assert!(!Arc::ptr_eq(&actual, &page));
            assert_eq!(*actual, expected);
            assert_ne!(actual.items, page.items);
            let again = area_scene_shared_with_check(&page, 2., &|| true).unwrap();
            assert!(Arc::ptr_eq(&again, &page));
        }
    }

    #[test]
    fn shared_scene_cancellation_discards_preflight_and_final_noop_result() {
        let page = Arc::new(PageScene {
            width: 8.,
            height: 8.,
            items: vec![
                Item::PopClip,
                Item::PushMask(Box::new(crate::MaskScene {
                    kind: crate::MaskKind::Alpha,
                    items: vec![Item::PopClip, Item::PopClip],
                    background: None,
                    transfer: None,
                })),
            ],
        });
        // Entry, every recursive item, and the final shared result must all be cancellable.
        for limit in 0..6 {
            let calls = AtomicUsize::new(0);
            assert!(
                area_scene_shared_with_check(&page, 2., &|| calls.fetch_add(1, Ordering::Relaxed)
                    < limit)
                .is_none()
            );
            assert_eq!(calls.load(Ordering::Relaxed), limit + 1);
        }
        assert!(Arc::ptr_eq(
            &page,
            &area_scene_shared_with_check(&page, 2., &|| true).unwrap()
        ));
    }

    #[test]
    fn checked_scene_preserves_unconditional_pixels_and_rejects_cancelled_entry() {
        let page = PageScene {
            width: 8.0,
            height: 8.0,
            items: vec![Item::Image {
                width: 8,
                height: 8,
                rgba: vec![127; 8 * 8 * 4],
                matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            }],
        };
        assert_eq!(
            area_scene_with_check(&page, 0.5, &|| true),
            Some(area_scene(&page, 0.5))
        );
        assert!(area_scene_with_check(&page, 0.5, &|| false).is_none());
    }

    #[test]
    fn cancellation_interrupts_one_image_between_output_rows() {
        let calls = AtomicUsize::new(0);
        let result = filtered_pixels(&[255; 8 * 8 * 4], 8, 8, 4, 4, None, &|| {
            // Four horizontal spans and the first row pass; the second cancels.
            calls.fetch_add(1, Ordering::Relaxed) + 1 < 6
        });
        assert!(
            result.is_err(),
            "cancellation must not fall back to the original image"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn cancellation_inside_nested_mask_discards_the_entire_scene() {
        let page = PageScene {
            width: 8.0,
            height: 8.0,
            items: vec![
                Item::PopClip,
                Item::PushMask(Box::new(crate::MaskScene {
                    kind: crate::MaskKind::Alpha,
                    items: vec![Item::PopClip, Item::PopClip],
                    background: None,
                    transfer: None,
                })),
            ],
        };
        let calls = AtomicUsize::new(0);
        let result = area_scene_with_check(&page, 0.5, &|| {
            // Scene, outer item, mask, first nested item pass; second cancels.
            calls.fetch_add(1, Ordering::Relaxed) + 1 < 5
        });
        assert!(result.is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn checkerboard_reduces_to_its_theoretical_mean() {
        let mut pixels = Vec::new();
        for y in 0..12 {
            for x in 0..12 {
                let c = if (x + y) % 2 == 0 { 0 } else { 255 };
                pixels.extend_from_slice(&[c, c, c, 255]);
            }
        }
        let (mut w, mut h) = (12, 12);
        let mut matrix = [1.0, 0.0, 0.0, 1.0, 3.0, 5.0];
        filter_image(&mut w, &mut h, &mut pixels, &mut matrix, 0.25);
        assert_eq!((w, h), (3, 3));
        assert!(pixels.chunks_exact(4).all(|p| p == [128, 128, 128, 255]));
        assert_eq!(matrix, [4.0, 0.0, 0.0, 4.0, 3.0, 5.0]);
    }

    #[test]
    fn alpha_weighting_avoids_transparent_colour_halos() {
        let mut pixels = vec![255, 0, 0, 255, 0, 0, 255, 0];
        let (mut w, mut h) = (2, 1);
        let mut matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        filter_image(&mut w, &mut h, &mut pixels, &mut matrix, 0.5);
        assert_eq!(pixels, [255, 0, 0, 128]);
    }

    #[test]
    fn fractional_footprints_integrate_each_source_pixel() {
        let mut pixels = vec![0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255];
        let (mut w, mut h) = (3, 1);
        let mut matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        filter_image(&mut w, &mut h, &mut pixels, &mut matrix, 0.5);
        assert_eq!(pixels, [85, 85, 85, 255, 85, 85, 85, 255]);
        assert_eq!(matrix[0], 1.5);
    }

    /// Scanned books store pages sideways: the image matrix is a quarter turn.
    /// Area filtering must still apply, the page rectangle must not move, and the
    /// reduction must reach the same mean.
    #[test]
    fn quarter_turn_images_filter_and_keep_their_page_rectangle() {
        let mut pixels = Vec::new();
        for y in 0..12 {
            for x in 0..12 {
                let c = if (x + y) % 2 == 0 { 0 } else { 255 };
                pixels.extend_from_slice(&[c, c, c, 255]);
            }
        }
        // 90° turn plus a 0.5 scale: an A4 scan laid on its side on the page.
        let matrix = [0.0, 0.5, -0.5, 0.0, 40.0, 7.0];
        let (mut w, mut h) = (12, 12);
        let mut filtered = matrix;
        filter_image(&mut w, &mut h, &mut pixels, &mut filtered, 0.5);
        assert_eq!((w, h), (3, 3), "a quarter turn still shrinks by the scale");
        assert!(
            pixels.chunks_exact(4).all(|p| p == [128, 128, 128, 255]),
            "the mean of the checkerboard is the same whichever way it is turned"
        );
        assert_eq!(filtered, [0.0, 2.0, -2.0, 0.0, 40.0, 7.0]);
        let step = 12.0 / f32::from(w as u16); // source pixels per filtered pixel
        for (x, y) in [(0.0, 0.0), (12.0, 0.0), (12.0, 12.0), (0.0, 12.0)] {
            let before = corner(&matrix, x, y);
            let after = corner(&filtered, x / step, y / step);
            assert!((before.0 - after.0).abs() < 1e-4 && (before.1 - after.1).abs() < 1e-4);
        }
    }

    #[test]
    fn sheared_and_nonuniform_images_keep_bilinear() {
        for matrix in [
            [1.0, 0.0, 0.5, 1.0, 0.0, 0.0], // shear
            [1.0, 0.0, 0.0, 2.0, 0.0, 0.0], // stretched
            [0.0, 0.0, 0.0, 0.0, 0.0, 0.0], // degenerate
        ] {
            let mut pixels = vec![0u8; 8 * 8 * 4];
            let (mut w, mut h) = (8, 8);
            assert!(
                filtered_image(w, h, &pixels, matrix, 0.25).is_none(),
                "{matrix:?}"
            );
            let mut probe = matrix;
            filter_image(&mut w, &mut h, &mut pixels, &mut probe, 0.25);
            assert_eq!((w, h), (8, 8));
        }
    }

    fn random_pixels(width: u32, height: u32, state: &mut u64) -> Vec<u8> {
        (0..width as usize * height as usize * 4)
            .map(|_| {
                *state ^= *state << 13;
                *state ^= *state >> 7;
                *state ^= *state << 17;
                *state as u8
            })
            .collect()
    }

    #[test]
    fn optimized_rows_match_independent_legacy_at_every_worker_count() {
        let pools: Vec<_> = [1, 2, 4]
            .into_iter()
            .map(|threads| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
            })
            .collect();
        let mut state = 0x6a09_e667_f3bc_c909;
        let mut cases = vec![(1, 1), (1, 257), (257, 1), (3, 7), (513, 515)];
        for i in 0..32 {
            cases.push((3 + i * 2, 1 + (i * 17) % 83));
        }
        for (width, height) in cases {
            let mut source = random_pixels(width, height, &mut state);
            // Include fully transparent, opaque, and minimally nonzero-alpha edges.
            for (index, pixel) in source.chunks_exact_mut(4).enumerate() {
                match index % 7 {
                    0 => pixel[3] = 0,
                    1 => pixel[3] = 255,
                    2 => pixel[3] = 1,
                    _ => {}
                }
            }
            for scale in [0.013_f64, 0.35, 0.73, 0.999] {
                let target_w = (f64::from(width) * scale).ceil().max(1.0) as u32;
                let target_h = (f64::from(height) * scale).ceil().max(1.0) as u32;
                let reference =
                    legacy_pixels(&source, width, height, target_w, target_h, &|| true).unwrap();
                for pool in std::iter::once(None).chain(pools.iter().map(Some)) {
                    let actual =
                        filtered_pixels(&source, width, height, target_w, target_h, pool, &|| true)
                            .unwrap();
                    assert_eq!(
                        actual, reference,
                        "{width}x{height} -> {target_w}x{target_h}"
                    );
                }
            }
        }
    }

    #[test]
    fn transparent_hidden_colours_do_not_leak_in_parallel_rows() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut state = 0xbb67_ae85_84ca_a73b;
        let mut source = random_pixels(129, 131, &mut state);
        for pixel in source.chunks_exact_mut(4) {
            pixel[3] = 0;
        }
        let pixels = filtered_pixels(&source, 129, 131, 47, 49, Some(&pool), &|| true).unwrap();
        assert!(pixels.iter().all(|byte| *byte == 0));
        assert_eq!(
            pixels,
            legacy_pixels(&source, 129, 131, 47, 49, &|| true).unwrap()
        );
    }

    #[test]
    fn parallel_cancellation_discards_partial_rows_and_joins_workers() {
        for workers in [1, 2, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            let calls = AtomicUsize::new(0);
            let result = filtered_pixels(
                &[127; 257 * 259 * 4],
                257,
                259,
                129,
                131,
                Some(&pool),
                &|| calls.fetch_add(1, Ordering::Relaxed) < 129 + 3,
            );
            assert!(
                result.is_err(),
                "cancelled rows must never return a pixel buffer"
            );
            let stopped_at = calls.load(Ordering::Relaxed);
            assert!(stopped_at >= 133);
            assert!(stopped_at <= 129 + 131);
            // The install/try_for_each has joined all workers when it returns.
            pool.install(|| {});
            assert_eq!(calls.load(Ordering::Relaxed), stopped_at);
        }
    }

    #[test]
    fn cancellation_during_weights_or_final_publication_returns_no_buffer() {
        for limit in [0, 2, 4 + 4] {
            let calls = AtomicUsize::new(0);
            assert!(
                filtered_pixels(&[255; 8 * 8 * 4], 8, 8, 4, 4, None, &|| calls
                    .fetch_add(1, Ordering::Relaxed)
                    < limit,)
                .is_err()
            );
        }
        let calls = AtomicUsize::new(0);
        assert!(
            legacy_pixels(&[255; 8 * 8 * 4], 8, 8, 4, 4, &|| calls
                .fetch_add(1, Ordering::Relaxed)
                < 4,)
            .is_err()
        );
    }

    fn corner(matrix: &[f32; 6], x: f32, y: f32) -> (f32, f32) {
        (
            matrix[0] * x + matrix[2] * y + matrix[4],
            matrix[1] * x + matrix[3] * y + matrix[5],
        )
    }
}
