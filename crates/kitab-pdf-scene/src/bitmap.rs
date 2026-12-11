//! Bounded, row-parallel pixel transforms used while compiling PDF images into a scene.
//!
//! Every transform keeps the byte-level result of the previous per-pixel loops: channel order,
//! alpha, integer rounding and edge behavior are unchanged. The gains come from (a) writing one
//! packed 32-bit pixel at a time instead of four separate byte appends, and (b) splitting
//! independent output rows across a small, reusable pool for images above the thresholds below.
//!
//! `KITAB_PDF_BITMAP_LEGACY=1` restores the old serial byte loops, for A/B measurement.
//! `KITAB_PDF_BITMAP_THREADS=1` keeps the packed path but forces it onto one thread.
//! `KITAB_PDF_BITMAP_PREV=1` keeps the packed path but restores the previous per-pixel
//! interpolation and four-byte coverage stores, for A/B against the fused versions.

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

/// Selects the packed implementations that preceded the D79 fused store and row-pair cache.
///
/// `KITAB_PDF_BITMAP_PREV=1` restores them so a real page can be A/B compared without
/// keeping a second binary; both versions must stay byte-identical.
fn previous_bitmap() -> bool {
    static PREVIOUS: OnceLock<bool> = OnceLock::new();
    *PREVIOUS.get_or_init(|| std::env::var("KITAB_PDF_BITMAP_PREV").is_ok_and(|value| value == "1"))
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

pub(crate) fn pool_for_bitmap(width: u32, height: u32) -> Option<&'static ThreadPool> {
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

/// Write one native-endian 32-bit pixel (its bytes are `[r, g, b, a]`).
///
/// The LUT holds `u32::from_ne_bytes`, so this writes exactly the four bytes
/// `write_packed` would, in one store instead of a four-byte copy.
fn write_packed_u32(destination: &mut [MaybeUninit<u8>], packed: u32) {
    debug_assert_eq!(destination.len(), 4);
    // SAFETY: four `MaybeUninit<u8>` slots are initialized by the store; the destination may
    // be unaligned (row starts are 4-byte aligned here, but the helper must not rely on it).
    unsafe {
        std::ptr::write_unaligned(destination.as_mut_ptr().cast::<u32>(), packed);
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

/// Whether the WIC buffer is converted in place rather than copied first.
///
/// Default on. Measured on a 26-page scanned book at 1x (D78): conversion
/// 3.32 → 1.15 ms per page (2.87x) and peak working set 311.1 → 284.1 MB,
/// with byte-identical output on every page. `KITAB_PDF_JPEG_INPLACE=0`
/// restores the copying baseline for A/B.
fn inplace_bgra() -> bool {
    static INPLACE: OnceLock<bool> = OnceLock::new();
    *INPLACE
        .get_or_init(|| std::env::var("KITAB_PDF_JPEG_INPLACE").map_or(true, |value| value != "0"))
}

/// Swizzle an exclusively owned WIC BGRA buffer into straight RGBA8.
///
/// Only the red and blue bytes move; alpha and every sample value are kept, so
/// the result is byte-identical to [`rgba_from_bgra`] while reusing the decode
/// allocation instead of holding a second full-size buffer.
pub(crate) fn rgba_from_owned_bgra(mut source: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
    let valid = row_layout(width, height, 4)
        .is_some_and(|(stride, _, len)| stride > 0 && len == source.len());
    if !inplace_bgra() || !valid || legacy() {
        return rgba_from_bgra(&source, width, height);
    }
    swizzle_bgra_in_place(&mut source, width, height);
    source
}

fn swizzle_bgra_in_place(source: &mut [u8], width: u32, height: u32) {
    let row = |bytes: &mut [u8]| {
        for pixel in bytes.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
    };
    if let Some(pool) = pool_for_bitmap(width, height) {
        pool.install(|| source.par_chunks_mut(width as usize * 4).for_each(row));
    } else {
        row(source);
    }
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
///
/// The LUT holds the whole native-endian pixel, so each sample is one 32-bit store instead of a
/// four-byte copy; the bytes are identical to `rgba_from_coverage_previous`. That function is
/// reachable with `KITAB_PDF_BITMAP_PREV=1` for A/B measurement.
pub(crate) fn rgba_from_coverage(
    source: &[u8],
    width: u32,
    height: u32,
    rgb: [u8; 3],
    alpha: u8,
) -> Vec<u8> {
    let rows_match = (width as usize)
        .checked_mul(height as usize)
        .is_some_and(|pixels| pixels == source.len() && pixels > 0);
    if legacy() || !rows_match {
        return rgba_from_coverage_legacy(source, rgb, alpha);
    }
    if previous_bitmap() {
        return rgba_from_coverage_previous(source, width, height, rgb, alpha);
    }

    let lut: [u32; 256] = std::array::from_fn(|value| {
        let pixel_alpha = (value as u16 * u16::from(alpha) / 255) as u8;
        u32::from_ne_bytes([rgb[0], rgb[1], rgb[2], pixel_alpha])
    });
    let source_stride = width as usize;
    let Some(output_len) = source.len().checked_mul(4) else {
        return rgba_from_coverage_legacy(source, rgb, alpha);
    };
    let mut output = uninit_bytes(output_len);
    let rows = |output: &mut [MaybeUninit<u8>], source: &[u8]| {
        for (rgba, &value) in output.chunks_exact_mut(4).zip(source) {
            write_packed_u32(rgba, lut[usize::from(value)]);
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

fn rgba_from_coverage_previous(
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

/// One axis of a centre-aligned bilinear sample. Precompute horizontal maps once
/// rather than doing divisions and bounds checks for every channel of every pixel.
#[derive(Clone, Copy)]
struct AxisSample {
    low: usize,
    high: usize,
    weight: f64,
}

fn axis_samples(source: u32, output: u32) -> Vec<AxisSample> {
    (0..output)
        .map(|position| {
            let at = ((f64::from(position) + 0.5) * f64::from(source) / f64::from(output) - 0.5)
                .clamp(0.0, f64::from(source - 1));
            let low = at.floor() as usize;
            AxisSample {
                low,
                high: (low + 1).min(source as usize - 1),
                weight: at - low as f64,
            }
        })
        .collect()
}

fn sample_channel<const CHANNELS: usize>(
    data: &[u8],
    width: usize,
    x: AxisSample,
    y: AxisSample,
    channel: usize,
) -> u8 {
    let at = |xx, yy| f64::from(data[(yy * width + xx) * CHANNELS + channel]);
    let top = at(x.low, y.low) * (1.0 - x.weight) + at(x.high, y.low) * x.weight;
    let bottom = at(x.low, y.high) * (1.0 - x.weight) + at(x.high, y.high) * x.weight;
    (top * (1.0 - y.weight) + bottom * y.weight).round() as u8
}

/// Validated geometry for interpolating a colour plane and a finer mask onto one grid.
struct FusedPlan {
    out_width: u32,
    out_height: u32,
    row_bytes: usize,
    output_len: usize,
    exact_alpha: bool,
}

fn plan_fused_grid<const CHANNELS: usize>(
    source_len: usize,
    width: u32,
    height: u32,
    alpha_len: usize,
    alpha_width: u32,
    alpha_height: u32,
) -> Option<FusedPlan> {
    if width == 0
        || height == 0
        || alpha_width == 0
        || alpha_height == 0
        || (alpha_width <= width && alpha_height <= height)
    {
        return None;
    }
    let source_len_expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(CHANNELS)?;
    let alpha_len_expected = (alpha_width as usize).checked_mul(alpha_height as usize)?;
    if source_len != source_len_expected || alpha_len != alpha_len_expected {
        return None;
    }
    let out_width = width.max(alpha_width);
    let out_height = height.max(alpha_height);
    let row_bytes = (out_width as usize).checked_mul(4)?;
    let output_len = row_bytes.checked_mul(out_height as usize)?;
    // The CPU image resource has u16 dimensions; the scene cache's 256 MiB
    // budget is checked only *after* compilation. Bound this new Cartesian grid
    // before allocation (e.g. 65535x1 colour plus 1x65535 alpha is 16 GiB).
    const MAX_FUSED_BYTES: usize = 256 * 1024 * 1024;
    if out_width > u32::from(u16::MAX)
        || out_height > u32::from(u16::MAX)
        || output_len > MAX_FUSED_BYTES
    {
        return None;
    }
    Some(FusedPlan {
        out_width,
        out_height,
        row_bytes,
        output_len,
        exact_alpha: alpha_width == out_width && alpha_height == out_height,
    })
}

/// The horizontally interpolated top and bottom source rows for one band of output rows.
///
/// `axis_samples` maps a run of consecutive output rows to the same pair of source rows, so a
/// row-parallel split only recomputes the horizontal pass when that pair changes. The values
/// are the exact `top`/`bottom` terms of `sample_channel`, which keeps the rounding identical.
struct RowPair<const CHANNELS: usize> {
    rows: Option<(usize, usize)>,
    top: Vec<f64>,
    bottom: Vec<f64>,
}

impl<const CHANNELS: usize> RowPair<CHANNELS> {
    fn new(columns: usize) -> Self {
        Self {
            rows: None,
            top: vec![0.0; CHANNELS * columns],
            bottom: vec![0.0; CHANNELS * columns],
        }
    }

    fn prepare(
        &mut self,
        source: &[u8],
        width: usize,
        samples: &[AxisSample],
        (top_row, bottom_row): (usize, usize),
    ) {
        if self.rows == Some((top_row, bottom_row)) {
            return;
        }
        let columns = samples.len();
        for (x, sample) in samples.iter().enumerate() {
            let top_left = (top_row * width + sample.low) * CHANNELS;
            let top_right = (top_row * width + sample.high) * CHANNELS;
            let bottom_left = (bottom_row * width + sample.low) * CHANNELS;
            let bottom_right = (bottom_row * width + sample.high) * CHANNELS;
            for channel in 0..CHANNELS {
                self.top[channel * columns + x] = f64::from(source[top_left + channel])
                    * (1.0 - sample.weight)
                    + f64::from(source[top_right + channel]) * sample.weight;
                self.bottom[channel * columns + x] = f64::from(source[bottom_left + channel])
                    * (1.0 - sample.weight)
                    + f64::from(source[bottom_right + channel]) * sample.weight;
            }
        }
        self.rows = Some((top_row, bottom_row));
    }
}

/// MRC scans store low-frequency colour separately from fine text coverage. Never
/// reduce that coverage to the colour grid: preserve the larger grid on *each*
/// axis and interpolate the other plane onto it. The caller compensates the image
/// matrix for the new dimensions, retaining a single quad and its edge coverage.
///
/// When the mask already sits on the output grid (the usual MRC case) the horizontal
/// pass is shared by every output row that maps to the same source row pair. The
/// per-pixel arithmetic and rounding are unchanged; `KITAB_PDF_BITMAP_PREV=1`
/// selects the previous per-pixel implementation for A/B.
fn higher_resolution_alpha<const CHANNELS: usize>(
    source: &[u8],
    width: u32,
    height: u32,
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    let plan = plan_fused_grid::<CHANNELS>(
        source.len(),
        width,
        height,
        alpha.len(),
        alpha_width,
        alpha_height,
    )?;
    if previous_bitmap() || !plan.exact_alpha {
        return higher_resolution_alpha_previous::<CHANNELS>(
            &plan,
            source,
            width,
            height,
            alpha,
            alpha_width,
            alpha_height,
        );
    }

    let out_width = plan.out_width;
    let out_height = plan.out_height;
    let columns = out_width as usize;
    let color_x = axis_samples(width, out_width);
    let color_y = axis_samples(height, out_height);
    let mut output: Vec<MaybeUninit<u8>> = Vec::new();
    output.try_reserve_exact(plan.output_len).ok()?;
    // SAFETY: MaybeUninit permits uninitialized bytes; each row writes all slots.
    unsafe { output.set_len(plan.output_len) };
    let row = |pair: &mut RowPair<CHANNELS>, y: usize, out: &mut [MaybeUninit<u8>]| {
        let sample = color_y[y];
        pair.prepare(source, width as usize, &color_x, (sample.low, sample.high));
        let top_weight = 1.0 - sample.weight;
        for (x, pixel) in out.chunks_exact_mut(4).enumerate() {
            let red = (pair.top[x] * top_weight + pair.bottom[x] * sample.weight).round() as u8;
            let (green, blue) = if CHANNELS == 1 {
                (red, red)
            } else {
                (
                    (pair.top[columns + x] * top_weight + pair.bottom[columns + x] * sample.weight)
                        .round() as u8,
                    (pair.top[2 * columns + x] * top_weight
                        + pair.bottom[2 * columns + x] * sample.weight)
                        .round() as u8,
                )
            };
            write_packed(pixel, [red, green, blue, alpha[y * columns + x]]);
        }
    };
    if let Some(pool) = pool_for_bitmap(out_width, out_height) {
        pool.install(|| {
            output
                .par_chunks_mut(plan.row_bytes)
                .enumerate()
                .for_each_init(
                    || RowPair::<CHANNELS>::new(columns),
                    |pair, (y, out)| row(pair, y, out),
                );
        });
    } else {
        let mut pair = RowPair::<CHANNELS>::new(columns);
        for (y, out) in output.chunks_mut(plan.row_bytes).enumerate() {
            row(&mut pair, y, out);
        }
    }
    Some((assume_init_bytes(output), out_width, out_height))
}

fn higher_resolution_alpha_previous<const CHANNELS: usize>(
    plan: &FusedPlan,
    source: &[u8],
    width: u32,
    height: u32,
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    let out_width = plan.out_width;
    let out_height = plan.out_height;
    let mut output: Vec<MaybeUninit<u8>> = Vec::new();
    output.try_reserve_exact(plan.output_len).ok()?;
    // SAFETY: MaybeUninit permits uninitialized bytes; each row writes all slots.
    unsafe { output.set_len(plan.output_len) };
    let color_x = axis_samples(width, out_width);
    let color_y = axis_samples(height, out_height);
    // The common case keeps the mask's exact grid, with no alpha resampling at all.
    let exact_alpha = plan.exact_alpha;
    let alpha_x = (!exact_alpha).then(|| axis_samples(alpha_width, out_width));
    let alpha_y = (!exact_alpha).then(|| axis_samples(alpha_height, out_height));
    let row = |y: usize, out: &mut [MaybeUninit<u8>]| {
        for (x, pixel) in out.chunks_exact_mut(4).enumerate() {
            let red = sample_channel::<CHANNELS>(source, width as usize, color_x[x], color_y[y], 0);
            let (green, blue) = if CHANNELS == 1 {
                (red, red)
            } else {
                (
                    sample_channel::<CHANNELS>(source, width as usize, color_x[x], color_y[y], 1),
                    sample_channel::<CHANNELS>(source, width as usize, color_x[x], color_y[y], 2),
                )
            };
            let a = if exact_alpha {
                alpha[y * out_width as usize + x]
            } else {
                sample_channel::<1>(
                    alpha,
                    alpha_width as usize,
                    alpha_x.as_ref().unwrap()[x],
                    alpha_y.as_ref().unwrap()[y],
                    0,
                )
            };
            write_packed(pixel, [red, green, blue, a]);
        }
    };
    if let Some(pool) = pool_for_bitmap(out_width, out_height) {
        pool.install(|| {
            output
                .par_chunks_mut(plan.row_bytes)
                .enumerate()
                .for_each(|(y, out)| row(y, out))
        });
    } else {
        output
            .chunks_mut(plan.row_bytes)
            .enumerate()
            .for_each(|(y, out)| row(y, out));
    }
    Some((assume_init_bytes(output), out_width, out_height))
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
) -> Option<(Vec<u8>, u32, u32)> {
    if alpha_width > width || alpha_height > height {
        return higher_resolution_alpha::<3>(
            source,
            width,
            height,
            alpha,
            alpha_width,
            alpha_height,
        );
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3));
    let alpha_expected = (alpha_width as usize).checked_mul(alpha_height as usize);
    let expected = expected?;
    if source.len() != expected || alpha_expected != Some(alpha.len()) || width == 0 || height == 0
    {
        return None;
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
    Some((assume_init_bytes(output), width, height))
}

/// Expand Luma8 into straight RGBA8 while applying an image alpha plane.
pub(crate) fn rgba_from_luma_with_alpha(
    source: &[u8],
    width: u32,
    height: u32,
    alpha: &[u8],
    alpha_width: u32,
    alpha_height: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    if alpha_width > width || alpha_height > height {
        return higher_resolution_alpha::<1>(
            source,
            width,
            height,
            alpha,
            alpha_width,
            alpha_height,
        );
    }
    let expected = (width as usize).checked_mul(height as usize);
    let alpha_expected = (alpha_width as usize).checked_mul(alpha_height as usize);
    let expected = expected?;
    if source.len() != expected || alpha_expected != Some(alpha.len()) || width == 0 || height == 0
    {
        return None;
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
    Some((assume_init_bytes(output), width, height))
}

#[cfg(test)]
mod tests {
    use super::{
        higher_resolution_alpha, higher_resolution_alpha_previous, plan_fused_grid, rgba_from_bgra,
        rgba_from_bgra_legacy, rgba_from_coverage, rgba_from_coverage_legacy,
        rgba_from_coverage_previous, rgba_from_luma_with_alpha, rgba_from_rgb_with_alpha,
        shrink_mask, swizzle_bgra_in_place,
    };

    #[test]
    fn u32_coverage_lut_writes_the_same_bytes_as_the_previous_lut() {
        for (width, height) in [(1u32, 1u32), (17, 9), (257, 129), (600, 500)] {
            let source: Vec<u8> = (0..width as usize * height as usize)
                .map(|index| ((index * 73 + index / 11) % 256) as u8)
                .collect();
            for (rgb, alpha) in [
                ([0u8, 0, 0], 255u8),
                ([173, 41, 3], 0),
                ([9, 200, 255], 128),
                ([255, 255, 255], 254),
            ] {
                let previous = rgba_from_coverage_previous(&source, width, height, rgb, alpha);
                assert_eq!(
                    rgba_from_coverage(&source, width, height, rgb, alpha),
                    previous,
                    "{width}x{height} {rgb:?} alpha={alpha}"
                );
                assert_eq!(
                    rgba_from_coverage_legacy(&source, rgb, alpha),
                    previous,
                    "the serial reference must agree too"
                );
            }
        }
    }

    #[test]
    fn fused_row_pair_matches_previous_for_luma_and_rgb() {
        fn check<const CHANNELS: usize>(cases: &[(u32, u32, u32, u32)]) {
            for &(width, height, alpha_width, alpha_height) in cases {
                let source: Vec<u8> = (0..width as usize * height as usize * CHANNELS)
                    .map(|index| ((index * 37 + index / 5) % 256) as u8)
                    .collect();
                let alpha: Vec<u8> = (0..alpha_width as usize * alpha_height as usize)
                    .map(|index| ((index * 29 + index / 3) % 256) as u8)
                    .collect();
                let plan = plan_fused_grid::<CHANNELS>(
                    source.len(),
                    width,
                    height,
                    alpha.len(),
                    alpha_width,
                    alpha_height,
                )
                .expect("the test grids are valid");
                let previous = higher_resolution_alpha_previous::<CHANNELS>(
                    &plan,
                    &source,
                    width,
                    height,
                    &alpha,
                    alpha_width,
                    alpha_height,
                );
                let current = higher_resolution_alpha::<CHANNELS>(
                    &source,
                    width,
                    height,
                    &alpha,
                    alpha_width,
                    alpha_height,
                );
                assert_eq!(
                    current, previous,
                    "channels={CHANNELS} {width}x{height} mask {alpha_width}x{alpha_height}"
                );
            }
        }
        // Exact mask grid (the MRC case), a crossing pair with mask resampling,
        // and one large case that exercises the row-parallel pool.
        let cases = [
            (1u32, 1u32, 8u32, 8u32),
            (3, 2, 17, 9),
            (5, 7, 23, 31),
            (10, 4, 4, 9),
            (4, 3, 10, 9),
            (600, 500, 650, 520),
        ];
        check::<1>(&cases);
        check::<3>(&cases);
    }

    #[test]
    fn inplace_swizzle_matches_copied_conversion_and_keeps_the_allocation() {
        for (width, height) in [(1u32, 1u32), (17, 9), (1025, 257)] {
            let source: Vec<u8> = (0..width as usize * height as usize * 4)
                .map(|index| ((index * 37 + index / 7) % 256) as u8)
                .collect();
            let expected = rgba_from_bgra(&source, width, height);
            let expected_legacy = rgba_from_bgra_legacy(&source);
            assert_eq!(expected, expected_legacy);
            let mut owned = source.clone();
            let pointer = owned.as_ptr();
            let capacity = owned.capacity();
            swizzle_bgra_in_place(&mut owned, width, height);
            assert_eq!(owned, expected);
            assert_eq!(owned.as_ptr(), pointer, "the WIC allocation must be reused");
            assert_eq!(owned.capacity(), capacity);
        }
    }

    #[test]
    fn rgb_alpha_is_preserved_and_resampled_over_image_rect() {
        let rgb = [255, 0, 0, 0, 255, 0];
        let (exact, width, height) = rgba_from_rgb_with_alpha(&rgb, 2, 1, &[0, 255], 2, 1).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(exact, [255, 0, 0, 0, 0, 255, 0, 255]);

        // A one-pixel mask covers the whole image rectangle; both output pixels
        // must receive that alpha rather than silently becoming opaque.
        let (resized, width, height) = rgba_from_rgb_with_alpha(&rgb, 2, 1, &[128], 1, 1).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(resized, [255, 0, 0, 128, 0, 255, 0, 128]);
    }

    #[test]
    fn luma_alpha_keeps_luma_and_handles_mismatched_dimensions() {
        let (rgba, width, height) =
            rgba_from_luma_with_alpha(&[10, 240], 2, 1, &[0, 255], 2, 1).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgba, [10, 10, 10, 0, 240, 240, 240, 255]);
    }

    #[test]
    fn fine_alpha_is_exact_while_rgb_uses_pixel_centres() {
        let alpha = [0, 255, 64, 128, 192, 255, 0, 255];
        let (rgba, width, height) =
            rgba_from_rgb_with_alpha(&[255, 0, 0, 0, 0, 255], 2, 1, &alpha, 8, 1).unwrap();
        assert_eq!((width, height), (8, 1));
        let red = [255, 255, 223, 159, 96, 32, 0, 0];
        let blue = [0, 0, 32, 96, 159, 223, 255, 255];
        for (x, pixel) in rgba.chunks_exact(4).enumerate() {
            assert_eq!(pixel, [red[x], 0, blue[x], alpha[x]]);
        }
    }

    #[test]
    fn crossing_grids_preserve_the_finer_axis_of_each_plane() {
        let (rgba, width, height) =
            rgba_from_luma_with_alpha(&[10, 20, 30, 40], 4, 1, &[0, 64, 128, 255], 1, 4).unwrap();
        assert_eq!((width, height), (4, 4));
        for (y, row) in rgba.chunks_exact(16).enumerate() {
            for (x, pixel) in row.chunks_exact(4).enumerate() {
                let color = [10, 20, 30, 40][x];
                assert_eq!(pixel, [color, color, color, [0, 64, 128, 255][y]]);
            }
        }
    }

    #[test]
    fn fine_alpha_parallel_rows_are_fully_initialized() {
        let alpha: Vec<u8> = (0..1024 * 512).map(|i| (i % 251) as u8).collect();
        let (rgba, width, height) =
            rgba_from_luma_with_alpha(&[73], 1, 1, &alpha, 1024, 512).unwrap();
        assert_eq!((width, height), (1024, 512));
        assert_eq!(rgba.len(), alpha.len() * 4);
        for (pixel, alpha) in rgba.chunks_exact(4).zip(alpha) {
            assert_eq!(pixel, [73, 73, 73, alpha]);
        }
    }

    #[test]
    fn crossing_grids_are_bounded_before_rgba_allocation() {
        let color = vec![17; 65535];
        let alpha = vec![255; 65535];
        assert!(rgba_from_luma_with_alpha(&color, 65535, 1, &alpha, 1, 65535).is_none());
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
