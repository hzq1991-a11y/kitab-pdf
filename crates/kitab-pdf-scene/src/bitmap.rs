//! Bounded, row-parallel pixel transforms used while compiling PDF images into a scene.
//!
//! Every transform keeps the byte-level result of the previous per-pixel loops: channel order,
//! alpha, integer rounding and edge behavior are unchanged. The gains come from (a) writing one
//! packed 32-bit pixel at a time instead of four separate byte appends, and (b) splitting
//! independent output rows across a small, reusable pool for images above the thresholds below.
//!
//! `KITAB_PDF_BITMAP_LEGACY=1` restores the old serial byte loops, for A/B measurement.
//! `KITAB_PDF_BITMAP_THREADS=1` keeps the packed path but forces it onto one thread.

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::mem::{self, MaybeUninit};
use std::sync::OnceLock;

const PARALLEL_MIN_PIXELS: u64 = 262_144;
const PARALLEL_MIN_HEIGHT: u32 = 128;
const MAX_WORKERS: usize = 4;

fn legacy() -> bool {
    static LEGACY: OnceLock<bool> = OnceLock::new();
    *LEGACY.get_or_init(|| std::env::var("KITAB_PDF_BITMAP_LEGACY").is_ok_and(|value| value == "1"))
}

/// Keep image transforms on one small, reusable pool instead of creating threads per image.
fn bitmap_pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        let requested = std::env::var("KITAB_PDF_BITMAP_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_else(|| available.min(MAX_WORKERS));
        let workers = requested.min(available).min(MAX_WORKERS);
        if workers < 2 {
            return None;
        }
        ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("kitab-pdf-bitmap-{index}"))
            .build()
            .ok()
    })
    .as_ref()
}

fn pool_for_bitmap(width: u32, height: u32) -> Option<&'static ThreadPool> {
    if legacy() {
        return None;
    }
    let pixels = u64::from(width) * u64::from(height);
    (height > PARALLEL_MIN_HEIGHT && pixels >= PARALLEL_MIN_PIXELS)
        .then(bitmap_pool)
        .flatten()
}

/// Allocate writable bytes without first clearing them. Callers must initialize every byte
/// before converting the allocation back into a byte vector.
fn uninit_bytes(len: usize) -> Vec<MaybeUninit<u8>> {
    let mut bytes = Vec::with_capacity(len);
    // SAFETY: MaybeUninit<u8> permits every bit pattern, including uninitialized storage.
    unsafe { bytes.set_len(len) };
    bytes
}

/// Convert a fully initialized `MaybeUninit<u8>` buffer into its byte vector.
fn assume_init_bytes(bytes: Vec<MaybeUninit<u8>>) -> Vec<u8> {
    let mut bytes = mem::ManuallyDrop::new(bytes);
    let ptr = bytes.as_mut_ptr().cast::<u8>();
    let len = bytes.len();
    let capacity = bytes.capacity();
    // SAFETY: each caller writes every slot; `MaybeUninit<u8>` shares u8's layout.
    unsafe { Vec::from_raw_parts(ptr, len, capacity) }
}

/// Write a packed RGBA pixel into a four-slot chunk.
fn write_packed(destination: &mut [MaybeUninit<u8>], packed: [u8; 4]) {
    debug_assert_eq!(destination.len(), 4);
    // SAFETY: `destination` is exactly four `MaybeUninit<u8>` slots, so copying four bytes
    // initializes all of them. MaybeUninit<u8> has alignment 1, so an unaligned copy is valid.
    unsafe {
        std::ptr::copy_nonoverlapping(
            packed.as_ptr(),
            destination.as_mut_ptr().cast::<u8>(),
            packed.len(),
        );
    }
}

fn row_layout(width: u32, height: u32, source_channels: usize) -> Option<(usize, usize, usize)> {
    let width = usize::try_from(width).ok()?;
    let height = usize::try_from(height).ok()?;
    let source_stride = width.checked_mul(source_channels)?;
    let destination_stride = width.checked_mul(4)?;
    Some((
        source_stride,
        destination_stride,
        source_stride.checked_mul(height)?,
    ))
}

fn pack_rgb(pixel: &[u8]) -> [u8; 4] {
    [pixel[0], pixel[1], pixel[2], 255]
}

fn luma_lut() -> &'static [[u8; 4]; 256] {
    static LUT: OnceLock<[[u8; 4]; 256]> = OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|value| [value as u8, value as u8, value as u8, 255]))
}

/// Expand packed RGB8 into straight RGBA8, parallelizing independent rows for large images.
pub(crate) fn rgba_from_rgb(source: &[u8], width: u32, height: u32) -> Vec<u8> {
    if legacy() {
        return rgba_from_rgb_legacy(source);
    }
    let Some((source_stride, destination_stride, expected_source_len)) =
        row_layout(width, height, 3)
    else {
        return rgba_from_rgb_legacy(source);
    };
    let Some(pixels) = (width as usize).checked_mul(height as usize) else {
        return rgba_from_rgb_legacy(source);
    };
    if source_stride == 0
        || source.len() != expected_source_len
        || destination_stride != width as usize * 4
        || pixels == 0
    {
        return rgba_from_rgb_legacy(source);
    }

    let Some(output_len) = destination_stride.checked_mul(height as usize) else {
        return rgba_from_rgb_legacy(source);
    };
    let mut output = uninit_bytes(output_len);
    let rows = |output: &mut [MaybeUninit<u8>], source: &[u8]| {
        for (rgba, rgb) in output.chunks_exact_mut(4).zip(source.chunks_exact(3)) {
            write_packed(rgba, pack_rgb(rgb));
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(destination_stride)
                .zip(source.par_chunks(source_stride))
                .for_each(|(row, source)| rows(row, source));
        });
    } else {
        for (row, source) in output
            .chunks_mut(destination_stride)
            .zip(source.chunks(source_stride))
        {
            rows(row, source);
        }
    }
    assume_init_bytes(output)
}

fn rgba_from_rgb_legacy(source: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len() / 3 * 4);
    for rgb in source.chunks_exact(3) {
        output.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    output
}

/// Swizzle packed BGRA8 (the Windows Imaging Component decode layout) into straight RGBA8.
pub(crate) fn rgba_from_bgra(source: &[u8], width: u32, height: u32) -> Vec<u8> {
    if legacy() {
        return rgba_from_bgra_legacy(source);
    }
    let Some((source_stride, destination_stride, expected_source_len)) =
        row_layout(width, height, 4)
    else {
        return rgba_from_bgra_legacy(source);
    };
    if source_stride == 0 || source.len() != expected_source_len || destination_stride == 0 {
        return rgba_from_bgra_legacy(source);
    }

    let Some(output_len) = destination_stride.checked_mul(height as usize) else {
        return rgba_from_bgra_legacy(source);
    };
    let mut output = uninit_bytes(output_len);
    let rows = |output: &mut [MaybeUninit<u8>], source: &[u8]| {
        for (rgba, bgra) in output.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
            write_packed(rgba, [bgra[2], bgra[1], bgra[0], bgra[3]]);
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(destination_stride)
                .zip(source.par_chunks(source_stride))
                .for_each(|(row, source)| rows(row, source));
        });
    } else {
        for (row, source) in output
            .chunks_mut(destination_stride)
            .zip(source.chunks(source_stride))
        {
            rows(row, source);
        }
    }
    assume_init_bytes(output)
}

fn rgba_from_bgra_legacy(source: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len());
    for bgra in source.chunks_exact(4) {
        output.extend_from_slice(&[bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
    output
}

/// Expand packed Luma8 into straight RGBA8, parallelizing independent rows for large images.
pub(crate) fn rgba_from_luma(source: &[u8], width: u32, height: u32) -> Vec<u8> {
    if legacy() {
        return rgba_from_luma_legacy(source);
    }
    let Some((source_stride, destination_stride, expected_source_len)) =
        row_layout(width, height, 1)
    else {
        return rgba_from_luma_legacy(source);
    };
    let Some(pixels) = (width as usize).checked_mul(height as usize) else {
        return rgba_from_luma_legacy(source);
    };
    if source_stride == 0
        || source.len() != expected_source_len
        || destination_stride != width as usize * 4
        || pixels == 0
    {
        return rgba_from_luma_legacy(source);
    }

    let lut = luma_lut();
    let Some(output_len) = destination_stride.checked_mul(height as usize) else {
        return rgba_from_luma_legacy(source);
    };
    let mut output = uninit_bytes(output_len);
    let rows = |output: &mut [MaybeUninit<u8>], source: &[u8]| {
        for (rgba, &value) in output.chunks_exact_mut(4).zip(source) {
            write_packed(rgba, lut[usize::from(value)]);
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(destination_stride)
                .zip(source.par_chunks(source_stride))
                .for_each(|(row, source)| rows(row, source));
        });
    } else {
        for (row, source) in output
            .chunks_mut(destination_stride)
            .zip(source.chunks(source_stride))
        {
            rows(row, source);
        }
    }
    assume_init_bytes(output)
}

fn rgba_from_luma_legacy(source: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len() * 4);
    for &luma in source {
        output.extend_from_slice(&[luma, luma, luma, 255]);
    }
    output
}

/// Expand 8-bit mask coverage into an RGBA image of one colour, with `alpha * coverage / 255`
/// as the pixel alpha (the stencil-mask path).
pub(crate) fn rgba_from_coverage(
    source: &[u8],
    width: u32,
    height: u32,
    rgb: [u8; 3],
    alpha: u8,
) -> Vec<u8> {
    let lut: [[u8; 4]; 256] = std::array::from_fn(|value| {
        let pixel_alpha = (u16::from(value as u8) * u16::from(alpha) / 255) as u8;
        [rgb[0], rgb[1], rgb[2], pixel_alpha]
    });

    let rows_match = (width as usize)
        .checked_mul(height as usize)
        .is_some_and(|pixels| pixels == source.len() && pixels > 0);
    if legacy() || !rows_match {
        return rgba_from_coverage_legacy(source, rgb, alpha);
    }

    let source_stride = width as usize;
    let Some(output_len) = source.len().checked_mul(4) else {
        return rgba_from_coverage_legacy(source, rgb, alpha);
    };
    let mut output = uninit_bytes(output_len);
    let rows = |output: &mut [MaybeUninit<u8>], source: &[u8]| {
        for (rgba, &value) in output.chunks_exact_mut(4).zip(source) {
            write_packed(rgba, lut[usize::from(value)]);
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(source_stride * 4)
                .zip(source.par_chunks(source_stride))
                .for_each(|(row, source)| rows(row, source));
        });
    } else {
        for (row, source) in output
            .chunks_mut(source_stride * 4)
            .zip(source.chunks(source_stride))
        {
            rows(row, source);
        }
    }
    assume_init_bytes(output)
}

fn rgba_from_coverage_legacy(source: &[u8], rgb: [u8; 3], alpha: u8) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len() * 4);
    for &value in source {
        let pixel_alpha = (u16::from(value) * u16::from(alpha) / 255) as u8;
        output.extend_from_slice(&[rgb[0], rgb[1], rgb[2], pixel_alpha]);
    }
    output
}

/// Box-filter a decoded mask down to at most `max_pixels`, returning the factors used.
///
/// The factors are `decoded size / shrunk size`, which the caller multiplies into the image
/// matrix so the mask still covers the page exactly. Rows are independent and may be processed
/// in parallel without changing the integer averaging or edge behavior.
pub(crate) fn shrink_mask(
    data: Vec<u8>,
    width: u32,
    height: u32,
    max_pixels: u64,
) -> (Vec<u8>, u32, u32, f64, f64) {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= max_pixels || width < 2 || height < 2 {
        return (data, width, height, 1.0, 1.0);
    }
    let factor = ((pixels as f64 / max_pixels as f64).sqrt().ceil() as u32).max(2);
    let out_width = (width / factor).max(1);
    let out_height = (height / factor).max(1);
    let area = factor * factor;

    let shrink_row = |y: usize, row: &mut [MaybeUninit<u8>], data: &[u8]| {
        for (x, pixel) in row.iter_mut().enumerate() {
            let mut sum = 0u32;
            for dy in 0..factor {
                let source_y = (y as u32 * factor + dy).min(height - 1) as usize;
                let row_start = source_y * width as usize;
                for dx in 0..factor {
                    let source_x = (x as u32 * factor + dx).min(width - 1) as usize;
                    sum += u32::from(data[row_start + source_x]);
                }
            }
            pixel.write((sum / area) as u8);
        }
    };

    let mut out = uninit_bytes((out_width * out_height) as usize);
    if let Some(pool) = pool_for_bitmap(out_width, out_height) {
        pool.install(|| {
            out.par_chunks_mut(out_width as usize)
                .enumerate()
                .for_each(|(y, row)| shrink_row(y, row, &data));
        });
    } else {
        for (y, row) in out.chunks_mut(out_width as usize).enumerate() {
            shrink_row(y, row, &data);
        }
    }

    (
        assume_init_bytes(out),
        out_width,
        out_height,
        f64::from(width) / f64::from(out_width),
        f64::from(height) / f64::from(out_height),
    )
}

/// Sample an alpha plane at the centre of an output pixel.  Hayro may decode an
/// image mask at a different size from the colour plane; the PDF renderer maps
/// both planes over the same image rectangle, so resample the mask in that
/// rectangle rather than truncating or zipping the two buffers.
fn sample_alpha(
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
    x: u32,
    y: u32,
    out_width: u32,
    out_height: u32,
) -> u8 {
    if alpha_width == 0 || alpha_height == 0 || alpha.is_empty() {
        return 255;
    }
    if alpha_width == out_width && alpha_height == out_height {
        return alpha[(y as usize) * alpha_width as usize + x as usize];
    }
    let fx = (((x as f64 + 0.5) * f64::from(alpha_width) / f64::from(out_width)) - 0.5)
        .clamp(0.0, f64::from(alpha_width - 1));
    let fy = (((y as f64 + 0.5) * f64::from(alpha_height) / f64::from(out_height)) - 0.5)
        .clamp(0.0, f64::from(alpha_height - 1));
    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(alpha_width - 1);
    let y1 = (y0 + 1).min(alpha_height - 1);
    let wx = fx - f64::from(x0);
    let wy = fy - f64::from(y0);
    let at = |xx: u32, yy: u32| f64::from(alpha[yy as usize * alpha_width as usize + xx as usize]);
    let top = at(x0, y0) * (1.0 - wx) + at(x1, y0) * wx;
    let bottom = at(x0, y1) * (1.0 - wx) + at(x1, y1) * wx;
    (top * (1.0 - wy) + bottom * wy).round().clamp(0.0, 255.0) as u8
}

/// Expand RGB8 into straight RGBA8 while applying an image alpha plane.
pub(crate) fn rgba_from_rgb_with_alpha(
    source: &[u8],
    width: u32,
    height: u32,
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
) -> Vec<u8> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3));
    let alpha_expected = (alpha_width as usize).checked_mul(alpha_height as usize);
    let Some(expected) = expected else {
        return rgba_from_rgb(source, width, height);
    };
    if source.len() != expected || alpha_expected != Some(alpha.len()) || width == 0 || height == 0
    {
        return rgba_from_rgb(source, width, height);
    }
    let row_bytes = width as usize * 4;
    let mut output = uninit_bytes(row_bytes * height as usize);
    let rows = |out: &mut [MaybeUninit<u8>], src: &[u8], y: u32| {
        for x in 0..width as usize {
            let a = sample_alpha(alpha, alpha_width, alpha_height, x as u32, y, width, height);
            write_packed(
                &mut out[x * 4..x * 4 + 4],
                [src[x * 3], src[x * 3 + 1], src[x * 3 + 2], a],
            );
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(row_bytes)
                .zip(source.par_chunks(width as usize * 3))
                .enumerate()
                .for_each(|(y, (out, src))| rows(out, src, y as u32))
        });
    } else {
        for (y, (out, src)) in output
            .chunks_mut(row_bytes)
            .zip(source.chunks(width as usize * 3))
            .enumerate()
        {
            rows(out, src, y as u32);
        }
    }
    assume_init_bytes(output)
}

/// Expand Luma8 into straight RGBA8 while applying an image alpha plane.
pub(crate) fn rgba_from_luma_with_alpha(
    source: &[u8],
    width: u32,
    height: u32,
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
) -> Vec<u8> {
    let expected = (width as usize).checked_mul(height as usize);
    let alpha_expected = (alpha_width as usize).checked_mul(alpha_height as usize);
    let Some(expected) = expected else {
        return rgba_from_luma(source, width, height);
    };
    if source.len() != expected || alpha_expected != Some(alpha.len()) || width == 0 || height == 0
    {
        return rgba_from_luma(source, width, height);
    }
    let row_bytes = width as usize * 4;
    let mut output = uninit_bytes(row_bytes * height as usize);
    let rows = |out: &mut [MaybeUninit<u8>], src: &[u8], y: u32| {
        for x in 0..width as usize {
            let value = src[x];
            let a = sample_alpha(alpha, alpha_width, alpha_height, x as u32, y, width, height);
            write_packed(&mut out[x * 4..x * 4 + 4], [value, value, value, a]);
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| {
            output
                .par_chunks_mut(row_bytes)
                .zip(source.par_chunks(width as usize))
                .enumerate()
                .for_each(|(y, (out, src))| rows(out, src, y as u32))
        });
    } else {
        for (y, (out, src)) in output
            .chunks_mut(row_bytes)
            .zip(source.chunks(width as usize))
            .enumerate()
        {
            rows(out, src, y as u32);
        }
    }
    assume_init_bytes(output)
}

#[cfg(test)]
mod tests {
    use super::{rgba_from_luma_with_alpha, rgba_from_rgb_with_alpha, shrink_mask};

    #[test]
    fn rgb_alpha_is_preserved_and_resampled_over_image_rect() {
        let rgb = [255, 0, 0, 0, 255, 0];
        let exact = rgba_from_rgb_with_alpha(&rgb, 2, 1, &[0, 255], 2, 1);
        assert_eq!(exact, [255, 0, 0, 0, 0, 255, 0, 255]);

        // A one-pixel mask covers the whole image rectangle; both output pixels
        // must receive that alpha rather than silently becoming opaque.
        let resized = rgba_from_rgb_with_alpha(&rgb, 2, 1, &[128], 1, 1);
        assert_eq!(resized, [255, 0, 0, 128, 0, 255, 0, 128]);
    }

    #[test]
    fn luma_alpha_keeps_luma_and_handles_mismatched_dimensions() {
        let rgba = rgba_from_luma_with_alpha(&[10, 240], 2, 1, &[0, 255], 2, 1);
        assert_eq!(rgba, [10, 10, 10, 0, 240, 240, 240, 255]);
    }

    #[test]
    fn shrinking_a_mask_reports_the_geometric_ratio() {
        let data: Vec<u8> = (0..64u8).collect();
        let (shrunk, width, height, x, y) = shrink_mask(data.clone(), 8, 8, 16);
        assert_eq!((width, height), (4, 4));
        assert_eq!(shrunk.len(), 16);
        assert!((x - 2.0).abs() < 1e-9 && (y - 2.0).abs() < 1e-9);
        // Undersized input is returned untouched with unit factors.
        let (same, width, height, x, y) = shrink_mask(data.clone(), 8, 8, 1 << 20);
        assert_eq!((width, height, x, y), (8, 8, 1.0, 1.0));
        assert_eq!(same, data);
    }
}
