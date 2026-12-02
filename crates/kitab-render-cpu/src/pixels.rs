//! Pixel post-processing helpers for CPU-rendered BGRA/RGBA buffers.
//!
//! The public routines intentionally keep the renderer's byte semantics rather than
//! using a faster approximation.  In particular, premultiplication is exactly
//! `(channel * alpha + 127) / 255`, while the SIMD kernels use an equivalent integer
//! identity.  x86 kernels are selected at runtime so release binaries remain portable.

#[cfg(target_arch = "x86")]
use std::arch::x86 as arch;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64 as arch;

/// Premultiply RGB channels in an interleaved RGBA8 buffer.
///
/// Every complete four-byte pixel is transformed with the exact integer operation
/// `(channel * alpha + 127) / 255`; alpha is left unchanged.  A trailing one to three
/// bytes (if `rgba.len()` is not divisible by four) is left untouched.  The input need
/// not be aligned, and no allocation is performed.
#[inline]
pub fn premultiply_rgba(rgba: &mut [u8]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: the runtime check above is the proof required by this target-feature
            // function.  It only uses unaligned loads/stores and checks its chunk sizes.
            unsafe { premultiply_avx2(rgba) };
            return;
        }
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: the runtime check above is the proof required by this target-feature
            // function.  It only uses unaligned loads/stores and checks its chunk sizes.
            unsafe { premultiply_sse2(rgba) };
            return;
        }
    }
    premultiply_scalar(rgba);
}

/// Swap red and blue in an interleaved RGBA8 buffer, yielding BGRA8.
///
/// Complete pixels are swapped in place.  A trailing one to three bytes is left
/// untouched.  Applying this function twice restores the original bytes.
#[inline]
pub fn swap_red_blue(rgba: &mut [u8]) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: the runtime check above is the proof required by this target-feature
            // function.  It only uses unaligned loads/stores and checks its chunk sizes.
            unsafe { swap_avx2(rgba) };
            return;
        }
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: the runtime check above is the proof required by this target-feature
            // function.  It only uses unaligned loads/stores and checks its chunk sizes.
            unsafe { swap_sse2(rgba) };
            return;
        }
    }
    swap_scalar(rgba);
}

/// Apply the CPU text-contrast curve to a BGRA8 buffer.
///
/// `ink` is the darkest monochrome ink value.  Pixels whose RGB channels are exactly
/// equal use a 256-entry lookup table built from the same f32 expression as the scalar
/// renderer.  Near-gray pixels deliberately retain the original luma calculation, so
/// this helper does not broaden the scene's monochrome classification tolerance.
/// Alpha is preserved and incomplete trailing bytes are ignored.
#[inline]
pub fn text_contrast(bgra: &mut [u8], ink: f32, gamma: f32, gain: f32) {
    if (gamma - 1.0).abs() < 1.0e-3 && (gain - 1.0).abs() < 1.0e-3 {
        return;
    }
    let ink = ink.clamp(0.0, 0.98);
    let span = 1.0 - ink;
    let mut lut = [0u8; 256];
    for (gray, output) in lut.iter_mut().enumerate() {
        let value = gray as u8;
        *output = contrast_value(value, value, value, span, gamma, gain).unwrap_or(value);
    }
    for pixel in bgra.chunks_exact_mut(4) {
        let (blue, green, red) = (pixel[0], pixel[1], pixel[2]);
        if red == green && green == blue {
            let value = lut[usize::from(red)];
            pixel[0] = value;
            pixel[1] = value;
            pixel[2] = value;
        } else if let Some(value) = contrast_value(blue, green, red, span, gamma, gain) {
            pixel[0] = value;
            pixel[1] = value;
            pixel[2] = value;
        }
    }
}

#[inline(always)]
fn multiply_exact(channel: u8, alpha: u8) -> u8 {
    ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8
}

#[inline]
fn premultiply_scalar(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = pixel[3];
        pixel[0] = multiply_exact(pixel[0], alpha);
        pixel[1] = multiply_exact(pixel[1], alpha);
        pixel[2] = multiply_exact(pixel[2], alpha);
    }
}

#[inline]
fn swap_scalar(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "sse2")]
unsafe fn premultiply_sse2(rgba: &mut [u8]) {
    use arch::*;

    let (body, tail) = rgba.as_chunks_mut::<16>();
    let zero = _mm_setzero_si128();
    let add_128 = _mm_set1_epi16(128);
    let alpha_mask = _mm_set1_epi32(0xff00_0000u32 as i32);
    for chunk in body {
        // SAFETY: `chunk` is exactly 16 bytes; loadu/storeu accept any alignment.
        let value = unsafe { _mm_loadu_si128(chunk.as_ptr().cast()) };
        let alpha = _mm_srli_epi32(value, 24);
        let alpha = _mm_or_si128(
            alpha,
            _mm_or_si128(
                _mm_slli_epi32(alpha, 8),
                _mm_or_si128(_mm_slli_epi32(alpha, 16), _mm_slli_epi32(alpha, 24)),
            ),
        );
        let channels_lo = _mm_unpacklo_epi8(value, zero);
        let channels_hi = _mm_unpackhi_epi8(value, zero);
        let alpha_lo = _mm_unpacklo_epi8(alpha, zero);
        let alpha_hi = _mm_unpackhi_epi8(alpha, zero);
        // For 0 <= c*a <= 65025, t=c*a+128 is at most 65153 and
        // t+(t>>8) <= 65407, so no u16 addition can wrap.  This identity is
        // exactly floor((c*a+127)/255), including zero and opaque alpha.
        let rounded_lo = _mm_add_epi16(_mm_mullo_epi16(channels_lo, alpha_lo), add_128);
        let rounded_hi = _mm_add_epi16(_mm_mullo_epi16(channels_hi, alpha_hi), add_128);
        let result_lo = _mm_srli_epi16(_mm_add_epi16(rounded_lo, _mm_srli_epi16(rounded_lo, 8)), 8);
        let result_hi = _mm_srli_epi16(_mm_add_epi16(rounded_hi, _mm_srli_epi16(rounded_hi, 8)), 8);
        let result = _mm_packus_epi16(result_lo, result_hi);
        let result = _mm_or_si128(
            _mm_andnot_si128(alpha_mask, result),
            _mm_and_si128(alpha_mask, value),
        );
        // SAFETY: `chunk` is exactly 16 bytes; storeu accepts any alignment.
        unsafe { _mm_storeu_si128(chunk.as_mut_ptr().cast(), result) };
    }
    premultiply_scalar(tail);
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn premultiply_avx2(rgba: &mut [u8]) {
    use arch::*;

    let (body, tail) = rgba.as_chunks_mut::<32>();
    let zero = _mm256_setzero_si256();
    let add_128 = _mm256_set1_epi16(128);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    for chunk in body {
        // SAFETY: `chunk` is exactly 32 bytes; loadu/storeu accept any alignment.
        let value = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
        let alpha = _mm256_srli_epi32(value, 24);
        let alpha = _mm256_or_si256(
            alpha,
            _mm256_or_si256(
                _mm256_slli_epi32(alpha, 8),
                _mm256_or_si256(_mm256_slli_epi32(alpha, 16), _mm256_slli_epi32(alpha, 24)),
            ),
        );
        let channels_lo = _mm256_unpacklo_epi8(value, zero);
        let channels_hi = _mm256_unpackhi_epi8(value, zero);
        let alpha_lo = _mm256_unpacklo_epi8(alpha, zero);
        let alpha_hi = _mm256_unpackhi_epi8(alpha, zero);
        // The unpack and pack operations are both local to 128-bit halves;
        // using matching low/high halves restores all eight pixels in order.
        // Bounds are identical to the SSE2 kernel: every u16 sum <= 65407.
        let rounded_lo = _mm256_add_epi16(_mm256_mullo_epi16(channels_lo, alpha_lo), add_128);
        let rounded_hi = _mm256_add_epi16(_mm256_mullo_epi16(channels_hi, alpha_hi), add_128);
        let result_lo = _mm256_srli_epi16(
            _mm256_add_epi16(rounded_lo, _mm256_srli_epi16(rounded_lo, 8)),
            8,
        );
        let result_hi = _mm256_srli_epi16(
            _mm256_add_epi16(rounded_hi, _mm256_srli_epi16(rounded_hi, 8)),
            8,
        );
        let result = _mm256_packus_epi16(result_lo, result_hi);
        let result = _mm256_or_si256(
            _mm256_andnot_si256(alpha_mask, result),
            _mm256_and_si256(alpha_mask, value),
        );
        // SAFETY: `chunk` is exactly 32 bytes; storeu accepts any alignment.
        unsafe { _mm256_storeu_si256(chunk.as_mut_ptr().cast(), result) };
    }
    premultiply_scalar(tail);
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "sse2")]
unsafe fn swap_sse2(rgba: &mut [u8]) {
    use arch::*;

    let (body, tail) = rgba.as_chunks_mut::<16>();
    let preserve_g_a = _mm_set1_epi32(0xff00_ff00u32 as i32);
    let red = _mm_set1_epi32(0x0000_00ff);
    let blue = _mm_set1_epi32(0x00ff_0000);
    for chunk in body {
        // SAFETY: `chunk` is exactly 16 bytes; loadu/storeu accept any alignment.
        let value = unsafe { _mm_loadu_si128(chunk.as_ptr().cast()) };
        let swapped = _mm_or_si128(
            _mm_and_si128(value, preserve_g_a),
            _mm_or_si128(
                _mm_and_si128(_mm_srli_epi32(value, 16), red),
                _mm_and_si128(_mm_slli_epi32(value, 16), blue),
            ),
        );
        // SAFETY: `chunk` is exactly 16 bytes; storeu accepts any alignment.
        unsafe { _mm_storeu_si128(chunk.as_mut_ptr().cast(), swapped) };
    }
    swap_scalar(tail);
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn swap_avx2(rgba: &mut [u8]) {
    use arch::*;

    let (body, tail) = rgba.as_chunks_mut::<32>();
    let preserve_g_a = _mm256_set1_epi32(0xff00_ff00u32 as i32);
    let red = _mm256_set1_epi32(0x0000_00ff);
    let blue = _mm256_set1_epi32(0x00ff_0000);
    for chunk in body {
        // SAFETY: `chunk` is exactly 32 bytes; loadu/storeu accept any alignment.
        let value = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
        let swapped = _mm256_or_si256(
            _mm256_and_si256(value, preserve_g_a),
            _mm256_or_si256(
                _mm256_and_si256(_mm256_srli_epi32(value, 16), red),
                _mm256_and_si256(_mm256_slli_epi32(value, 16), blue),
            ),
        );
        // SAFETY: `chunk` is exactly 32 bytes; storeu accepts any alignment.
        unsafe { _mm256_storeu_si256(chunk.as_mut_ptr().cast(), swapped) };
    }
    swap_scalar(tail);
}

#[inline]
fn contrast_value(blue: u8, green: u8, red: u8, span: f32, gamma: f32, gain: f32) -> Option<u8> {
    // Keep this operation order identical to the existing scalar text-contrast pass.
    let luma =
        (0.2126 * f32::from(red) + 0.7152 * f32::from(green) + 0.0722 * f32::from(blue)) / 255.0;
    if luma >= 0.999 {
        return None;
    }
    let coverage = ((1.0 - luma) / span).clamp(0.0, 1.0);
    if coverage <= 0.002 {
        return None;
    }
    let darker = (coverage.powf(gamma) * gain).clamp(0.0, 1.0);
    Some(((1.0 - darker * span) * 255.0).round().clamp(0.0, 255.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::{premultiply_rgba, swap_red_blue, text_contrast};

    type PixelKernel = unsafe fn(&mut [u8]);

    fn available_kernels() -> Vec<(&'static str, PixelKernel, PixelKernel)> {
        #[allow(unused_mut)]
        let mut kernels: Vec<(&'static str, PixelKernel, PixelKernel)> = vec![
            ("scalar", super::premultiply_scalar, super::swap_scalar),
            ("runtime", premultiply_rgba, swap_red_blue),
        ];
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if std::is_x86_feature_detected!("sse2") {
                kernels.push(("sse2", super::premultiply_sse2, super::swap_sse2));
            }
            if std::is_x86_feature_detected!("avx2") {
                kernels.push(("avx2", super::premultiply_avx2, super::swap_avx2));
            }
        }
        kernels
    }

    fn reference_premultiply(rgba: &mut [u8]) {
        for pixel in rgba.chunks_exact_mut(4) {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
            }
        }
    }

    #[test]
    fn every_backend_matches_all_65536_channel_alpha_pairs() {
        let mut pixels = Vec::with_capacity(256 * 256 * 4 + 3);
        for channel in 0u16..=255 {
            for alpha in 0u16..=255 {
                let c = channel as u8;
                pixels.extend_from_slice(&[c, c.wrapping_add(37), c ^ 0x5a, alpha as u8]);
            }
        }
        pixels.extend_from_slice(&[0x19, 0x38, 0x57]);
        for (name, premultiply, _) in available_kernels() {
            for offset in [0, 1, 7, 15, 16, 31, 32, 63] {
                let mut actual = vec![0xa5; offset];
                actual.extend_from_slice(&pixels);
                actual.extend_from_slice(&[0x81; 37]);
                let end = offset + pixels.len();
                let mut expected = actual.clone();
                reference_premultiply(&mut expected[offset..end]);
                // SAFETY: available_kernels only includes supported CPU backends.
                unsafe { premultiply(&mut actual[offset..end]) };
                assert_eq!(actual, expected, "{name}, offset {offset}");
            }
        }
    }

    #[test]
    fn every_backend_keeps_guards_alpha_and_all_small_remainders() {
        for (name, premultiply, swap) in available_kernels() {
            for offset in 0..64 {
                for len in 0..=96 {
                    let mut original = vec![0x6d; offset + len + 41];
                    for (index, byte) in original[offset..offset + len].iter_mut().enumerate() {
                        *byte = (index as u8).wrapping_mul(71).wrapping_add(len as u8);
                    }
                    let mut expected = original.clone();
                    reference_premultiply(&mut expected[offset..offset + len]);
                    let mut actual = original.clone();
                    // SAFETY: available_kernels only includes supported CPU backends.
                    unsafe { premultiply(&mut actual[offset..offset + len]) };
                    assert_eq!(
                        actual, expected,
                        "premultiply {name}, offset {offset}, len {len}"
                    );

                    let mut expected = original.clone();
                    for pixel in expected[offset..offset + len].chunks_exact_mut(4) {
                        let red = pixel[0];
                        pixel[0] = pixel[2];
                        pixel[2] = red;
                    }
                    let mut actual = original.clone();
                    // SAFETY: available_kernels only includes supported CPU backends.
                    unsafe { swap(&mut actual[offset..offset + len]) };
                    assert_eq!(actual, expected, "swap {name}, offset {offset}, len {len}");
                    // SAFETY: this is the same supported backend as the preceding call.
                    unsafe { swap(&mut actual[offset..offset + len]) };
                    assert_eq!(
                        actual, original,
                        "inverse {name}, offset {offset}, len {len}"
                    );
                }
            }
        }
    }

    fn reference_contrast(bgra: &mut [u8], ink: f32, gamma: f32, gain: f32) {
        if (gamma - 1.0).abs() < 1.0e-3 && (gain - 1.0).abs() < 1.0e-3 {
            return;
        }
        let ink = ink.clamp(0.0, 0.98);
        let span = 1.0 - ink;
        for pixel in bgra.chunks_exact_mut(4) {
            let luma = (0.2126 * f32::from(pixel[2])
                + 0.7152 * f32::from(pixel[1])
                + 0.0722 * f32::from(pixel[0]))
                / 255.0;
            if luma >= 0.999 {
                continue;
            }
            let coverage = ((1.0 - luma) / span).clamp(0.0, 1.0);
            if coverage <= 0.002 {
                continue;
            }
            let darker = (coverage.powf(gamma) * gain).clamp(0.0, 1.0);
            let value = ((1.0 - darker * span) * 255.0).round().clamp(0.0, 255.0) as u8;
            pixel[..3].fill(value);
        }
    }

    #[test]
    fn contrast_all_gray_values_and_near_gray_match_the_original_formula() {
        let mut input = vec![0x39];
        for gray in 0u16..=255 {
            let value = gray as u8;
            let near = value.saturating_add(1);
            input.extend_from_slice(&[value, value, value, value]);
            input.extend_from_slice(&[near, value, value, 0]);
            input.extend_from_slice(&[value, near, value, 127]);
            input.extend_from_slice(&[value, value, near, 255]);
        }
        // These near-white pixels exercise the original continue paths: neither
        // skipped pixels nor alpha may be rewritten to a grayscale value.
        input.extend_from_slice(&[255, 255, 254, 17, 254, 255, 255, 19]);
        input.extend_from_slice(&[0x42, 0x58, 0x67]);
        for (ink, gamma, gain) in [
            (0.0, 0.2, 1.0),
            (0.0, 0.7, 1.25),
            (0.1, 0.7, 1.25),
            (0.98, 1.0, 2.0),
            (-1.0, 0.9995, 1.0005),
            (2.0, 0.9, 1.1),
        ] {
            let mut actual = input.clone();
            let mut expected = input.clone();
            reference_contrast(&mut expected[1..], ink, gamma, gain);
            text_contrast(&mut actual[1..], ink, gamma, gain);
            assert_eq!(actual, expected, "ink={ink}, gamma={gamma}, gain={gain}");
        }
    }

    #[test]
    fn premultiply_all_channel_alpha_pairs_and_unaligned_tail() {
        // A one-byte prefix forces an unaligned start on ordinary allocations.  The
        // 3-byte suffix verifies that incomplete pixels are not read or modified.
        let mut data = vec![0xa5u8];
        for channel in 0u16..=255 {
            for alpha in 0u16..=255 {
                let c = channel as u8;
                let a = alpha as u8;
                data.extend_from_slice(&[c, c.wrapping_add(37), c ^ 0x5a, a]);
            }
        }
        data.extend_from_slice(&[0x11, 0x22, 0x33]);
        let original_tail = [0x11, 0x22, 0x33];
        premultiply_rgba(&mut data[1..]);
        let pixels = &data[1..1 + 256 * 256 * 4];
        for (index, pixel) in pixels.chunks_exact(4).enumerate() {
            let channel = (index / 256) as u16;
            let alpha = (index % 256) as u16;
            let expected = |value: u16| ((value * alpha + 127) / 255) as u8;
            assert_eq!(pixel[0], expected(channel));
            assert_eq!(pixel[1], expected((channel as u8).wrapping_add(37) as u16));
            assert_eq!(pixel[2], expected((channel as u8 ^ 0x5a) as u16));
            assert_eq!(pixel[3], alpha as u8);
        }
        assert_eq!(&data[data.len() - 3..], &original_tail);
    }

    #[test]
    fn swap_handles_unaligned_body_tail_and_is_its_own_inverse() {
        let mut data = vec![0x7eu8];
        for index in 0..257u32 {
            data.extend_from_slice(&[
                index as u8,
                index.wrapping_mul(3) as u8,
                index.wrapping_mul(7) as u8,
                index.wrapping_mul(11) as u8,
            ]);
        }
        data.extend_from_slice(&[0xde, 0xad]);
        let original = data.clone();
        swap_red_blue(&mut data[1..]);
        for (before, after) in original[1..1 + 257 * 4]
            .chunks_exact(4)
            .zip(data[1..1 + 257 * 4].chunks_exact(4))
        {
            assert_eq!(
                [after[0], after[1], after[2], after[3]],
                [before[2], before[1], before[0], before[3]]
            );
        }
        swap_red_blue(&mut data[1..]);
        assert_eq!(data, original);
    }

    #[test]
    fn text_contrast_lut_matches_formula_for_gray_and_keeps_near_gray_path() {
        let mut data = [80, 80, 80, 9, 80, 81, 80, 7];
        let mut expected = data;
        let ink = 0.1;
        let gamma = 0.7;
        let gain = 1.25;
        for pixel in expected.chunks_exact_mut(4) {
            let luma = (0.2126 * f32::from(pixel[2])
                + 0.7152 * f32::from(pixel[1])
                + 0.0722 * f32::from(pixel[0]))
                / 255.0;
            if luma >= 0.999 {
                continue;
            }
            let span = 1.0 - ink;
            let coverage = ((1.0 - luma) / span).clamp(0.0, 1.0);
            if coverage <= 0.002 {
                continue;
            }
            let darker = (coverage.powf(gamma) * gain).clamp(0.0, 1.0);
            let value = ((1.0 - darker * span) * 255.0).round().clamp(0.0, 255.0) as u8;
            pixel[..3].fill(value);
        }
        text_contrast(&mut data, ink, gamma, gain);
        assert_eq!(data, expected);
    }
}
