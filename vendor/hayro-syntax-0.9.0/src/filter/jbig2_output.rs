//! Exact MSB-first packed JBIG2 to PDF Luma8 output.
const LUMA: [[u8; 8]; 256] = {
    let mut lut = [[0; 8]; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut bit = 0;
        while bit < 8 {
            lut[byte][bit] = if byte & (128 >> bit) == 0 { 255 } else { 0 };
            bit += 1;
        }
        byte += 1;
    }
    lut
};

// `out` must be prefilled with 255, as required by the Luma8 sink.
pub(super) fn expand_row(words: &[u32], out: &mut [u8]) {
    let mut chunks = out.chunks_exact_mut(32);
    for (pixels, word) in chunks.by_ref().zip(words) {
        if *word == 0 {
            continue;
        }
        let b = word.to_be_bytes();
        pixels[0..8].copy_from_slice(&LUMA[b[0] as usize]);
        pixels[8..16].copy_from_slice(&LUMA[b[1] as usize]);
        pixels[16..24].copy_from_slice(&LUMA[b[2] as usize]);
        pixels[24..32].copy_from_slice(&LUMA[b[3] as usize]);
    }
    let tail = chunks.into_remainder();
    if !tail.is_empty() {
        let word = words[words.len() - 1];
        for (chunk, byte) in tail.chunks_mut(8).zip(word.to_be_bytes()) {
            chunk.copy_from_slice(&LUMA[byte as usize][..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;
    use alloc::{vec, vec::Vec};
    use super::*;
    #[test]
    fn packed_rows_match_pixel_output() {
        for width in [1usize, 7, 8, 9, 31, 32, 33, 63, 65, 3468] {
            for byte in 0..=255u32 {
                let words: Vec<_> = (0..width.div_ceil(32)).map(|i| byte.wrapping_mul(0x01010101).rotate_left(i as u32)).collect();
                let mut out = vec![255; width];
                expand_row(&words, &mut out);
                let expected: Vec<_> = (0..width).map(|x| if words[x/32] & (1 << (31-x%32)) == 0 {255} else {0}).collect();
                assert_eq!(out, expected, "width={width} byte={byte}");
            }
        }
    }
}
