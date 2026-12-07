//! Area prefiltering shared by CPU and GPU render requests.
use crate::{Item, PageScene, Paint};

/// Build one selected image level before tile clipping, keeping a common source
/// grid and halo for all tiles. Rotated/sheared images retain bilinear sampling.
/// Filtering reads source pixels directly, retaining only the selected output level.
pub fn area_scene(page: &PageScene, scale: f64) -> PageScene {
    PageScene {
        width: page.width,
        height: page.height,
        items: page
            .items
            .iter()
            .map(|item| filter_item(item, scale))
            .collect(),
    }
}

fn image(
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
    scale: f64,
) -> (u32, u32, Vec<u8>, [f32; 6]) {
    filtered_image(width, height, rgba, matrix, scale)
        .unwrap_or_else(|| (width, height, rgba.to_vec(), matrix))
}

fn paint(paint: &Paint, scale: f64) -> Paint {
    if let Paint::Image {
        width,
        height,
        rgba,
        matrix,
    } = paint
    {
        let (width, height, rgba, matrix) = image(*width, *height, rgba, *matrix, scale);
        Paint::Image {
            width,
            height,
            rgba,
            matrix,
        }
    } else {
        paint.clone()
    }
}

fn filter_item(item: &Item, scale: f64) -> Item {
    match item {
        Item::Image {
            width,
            height,
            rgba,
            matrix,
        } => {
            let (width, height, rgba, matrix) = image(*width, *height, rgba, *matrix, scale);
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
            paint: paint(source, scale),
            rule: *rule,
        },
        Item::Stroke {
            path,
            paint: source,
            stroke,
            transform,
        } => Item::Stroke {
            path: path.clone(),
            paint: paint(source, scale),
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
            paint: paint(source, scale),
        },
        Item::PushMask(mask) => Item::PushMask(Box::new(crate::MaskScene {
            kind: mask.kind,
            items: mask
                .items
                .iter()
                .map(|item| filter_item(item, scale))
                .collect(),
            background: mask.background,
            transfer: mask.transfer.clone(),
        })),
        _ => item.clone(),
    }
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

fn filtered_image(
    width: u32,
    height: u32,
    rgba: &[u8],
    mut matrix: [f32; 6],
    scale: f64,
) -> Option<(u32, u32, Vec<u8>, [f32; 6])> {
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
    let source_w = width;
    let source_h = height;
    let source_len = (source_w as usize)
        .checked_mul(source_h as usize)?
        .checked_mul(4)?;
    if rgba.len() != source_len {
        return None;
    }
    let rx = f64::from(source_w) / f64::from(target_w);
    let ry = f64::from(source_h) / f64::from(target_h);
    let mut pixels = vec![0; target_w as usize * target_h as usize * 4];
    for y in 0..target_h {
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
    // The image keeps its page rectangle: the first source axis (image x) grows by
    // `rx`, the second (image y) by `ry`. The translation stays put.
    matrix[0] = (f64::from(matrix[0]) * rx) as f32;
    matrix[1] = (f64::from(matrix[1]) * rx) as f32;
    matrix[2] = (f64::from(matrix[2]) * ry) as f32;
    matrix[3] = (f64::from(matrix[3]) * ry) as f32;
    Some((target_w, target_h, pixels, matrix))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn corner(matrix: &[f32; 6], x: f32, y: f32) -> (f32, f32) {
        (
            matrix[0] * x + matrix[2] * y + matrix[4],
            matrix[1] * x + matrix[3] * y + matrix[5],
        )
    }
}
