//! Chunk codecs 0-3 (and the documented-but-pending 4).
//!
//! Every codec turns the on-disk payload into the *decoded* bytes whose length is
//! recorded in the chunk table and whose CRC-32 is verified afterwards. Codecs 2/3
//! are "transform first, then zlib" (spec 02 §4.5): this module consumes the payload
//! **after** inflation, so `decode` is only responsible for the transform.

use crate::error::HepError;

/// Codec ids as stored in the container.
pub mod id {
    /// No compression, no transform.
    pub const STORED: u8 = 0;
    /// zlib (deflate) stream, no transform.
    pub const ZLIB: u8 = 1;
    /// Palette of 16-byte records + one index byte per record.
    pub const PALETTE: u8 = 2;
    /// Plane-transposed integers, ULEB128 + zigzag.
    pub const INT_VARINT: u8 = 3;
    /// Connected-path delta columns (only `geometry/clip-paths.d512`).
    pub const CONNECTED_PATHS: u8 = 4;
}

/// Human-readable codec name, for CLI output.
pub fn name(codec: u8) -> &'static str {
    match codec {
        id::STORED => "stored",
        id::ZLIB => "zlib",
        id::PALETTE => "palette",
        id::INT_VARINT => "int-varint",
        id::CONNECTED_PATHS => "connected-paths",
        _ => "unknown",
    }
}

/// Does the wire format wrap the transform in zlib?
pub fn is_zlib_wrapped(codec: u8) -> bool {
    matches!(
        codec,
        id::ZLIB | id::PALETTE | id::INT_VARINT | id::CONNECTED_PATHS
    )
}

/// Inflate a zlib stream.
pub fn inflate(raw: &[u8]) -> Result<Vec<u8>, HepError> {
    miniz_oxide::inflate::decompress_to_vec_zlib(raw).map_err(|e| HepError::Zlib {
        detail: format!("{e:?}"),
    })
}

/// Decode an already-inflated payload into its final bytes.
pub fn post_process(codec: u8, inflated: &[u8], decoded_len: u32) -> Result<Vec<u8>, HepError> {
    match codec {
        id::STORED | id::ZLIB => {
            if inflated.len() as u64 != u64::from(decoded_len) {
                return Err(HepError::DecodedLenMismatch {
                    expected: decoded_len,
                    actual: inflated.len(),
                });
            }
            Ok(inflated.to_vec())
        }
        id::PALETTE => palette(inflated, decoded_len),
        id::INT_VARINT => int_varint(inflated, decoded_len),
        id::CONNECTED_PATHS => Err(HepError::UnsupportedCodec { codec }),
        other => Err(HepError::UnknownCodec { codec: other }),
    }
}

/// codec 2: `u16 count | u16 0 | count*16 B records | one index byte per record`.
fn palette(payload: &[u8], decoded_len: u32) -> Result<Vec<u8>, HepError> {
    let layout = |detail: String| HepError::CodecLayout {
        codec: id::PALETTE,
        detail,
    };
    if payload.len() < 4 {
        return Err(layout(format!(
            "{} bytes is shorter than the 4-byte header",
            payload.len()
        )));
    }
    if !decoded_len.is_multiple_of(16) {
        return Err(layout(format!(
            "decoded_len {decoded_len} is not a multiple of 16"
        )));
    }
    let count = u16::from_le_bytes([payload[0], payload[1]]);
    if count == 0 || count > 256 {
        return Err(layout(format!("palette count {count} is outside 1..=256")));
    }
    let reserved = u16::from_le_bytes([payload[2], payload[3]]);
    if reserved != 0 {
        return Err(layout(format!("reserved field is {reserved}, expected 0")));
    }
    let count = usize::from(count);
    let records = count * 16;
    let expected = 4 + records + decoded_len as usize / 16;
    if payload.len() != expected {
        return Err(layout(format!(
            "payload is {} bytes, expected {expected}",
            payload.len()
        )));
    }
    let table = &payload[4..4 + records];
    let indices = &payload[4 + records..];
    let mut out = Vec::with_capacity(decoded_len as usize);
    for &idx in indices {
        let idx = usize::from(idx);
        if idx >= count {
            return Err(layout(format!(
                "palette index {idx} is out of range (count {count})"
            )));
        }
        out.extend_from_slice(&table[idx * 16..idx * 16 + 16]);
    }
    Ok(out)
}

/// codec 3: `mode u8 | n ULEB128 values`, where `n = decoded_len / 4`.
///
/// The integers are plane-transposed: word `i` is assembled from bytes
/// `i`, `n+i`, `2n+i`, `3n+i` before the transform is undone.
fn int_varint(payload: &[u8], decoded_len: u32) -> Result<Vec<u8>, HepError> {
    let layout = |detail: String| HepError::CodecLayout {
        codec: id::INT_VARINT,
        detail,
    };
    if !decoded_len.is_multiple_of(4) {
        return Err(layout(format!(
            "decoded_len {decoded_len} is not a multiple of 4"
        )));
    }
    let n = decoded_len as usize / 4;
    let (&mode, body) = payload
        .split_first()
        .ok_or_else(|| layout("empty payload".into()))?;
    if mode > 2 {
        return Err(layout(format!("unknown mode {mode}")));
    }
    // Upper bound on the encoded size keeps a hostile file from allocating without bound.
    if body.len() > 1 + 5 * n {
        return Err(layout(format!(
            "{} encoded bytes exceeds the 1+5n bound for n={n}",
            body.len()
        )));
    }
    let mut words = Vec::with_capacity(n);
    let mut offset = 0usize;
    let mut prev: u32 = 0;
    while offset < body.len() {
        let (raw, used) =
            read_varint(body, offset).ok_or_else(|| layout(format!("bad varint at {offset}")))?;
        offset += used;
        let value = match mode {
            0 => zigzag(raw as u32) as i32 as u32,
            1 => prev.wrapping_add((zigzag(raw as u32) as i32) as u32),
            _ => raw as u32,
        };
        prev = value;
        words.push(value);
        if words.len() > n {
            return Err(layout(format!("more than {n} integers")));
        }
    }
    if words.len() != n {
        return Err(layout(format!(
            "decoded {} integers, expected {n}",
            words.len()
        )));
    }
    // The decoded buffer is plane-transposed: plane k holds byte k of every word,
    // i.e. word `i` is assembled from bytes `i`, `n+i`, `2n+i`, `3n+i` (spec 02 §4.5).
    let mut out = vec![0u8; decoded_len as usize];
    for (i, word) in words.iter().enumerate() {
        for plane in 0..4 {
            out[plane * n + i] = (word >> (8 * plane)) as u8;
        }
    }
    Ok(out)
}

fn zigzag(v: u32) -> i64 {
    let magnitude = i64::from(v >> 1);
    if v & 1 == 0 {
        magnitude
    } else {
        -magnitude - 1
    }
}

/// Read one canonical ULEB128 that must fit in a `u32`.
pub(crate) fn read_varint(buf: &[u8], offset: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    let mut i = offset;
    while i < buf.len() {
        let byte = buf[i];
        i += 1;
        if shift == 28 && byte > 0x0f {
            return None; // would overflow u32
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            // Canonical encoding: a multi-byte varint may not end in 0x00.
            if i - offset > 1 && byte == 0 {
                return None;
            }
            return Some((value, i - offset));
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip_bounds() {
        assert_eq!(read_varint(&[0x00], 0), Some((0, 1)));
        assert_eq!(read_varint(&[0x7f], 0), Some((127, 1)));
        assert_eq!(read_varint(&[0x80, 0x01], 0), Some((128, 2)));
        assert_eq!(
            read_varint(&[0xff, 0xff, 0xff, 0xff, 0x0f], 0),
            Some((u32::MAX as u64, 5))
        );
        assert_eq!(read_varint(&[0xff, 0xff, 0xff, 0xff, 0x10], 0), None);
        assert_eq!(read_varint(&[0x80, 0x00], 0), None, "non-canonical");
        assert_eq!(read_varint(&[0x80], 0), None, "truncated");
    }

    #[test]
    fn palette_is_inverse_of_indexing() {
        // two records, indices [1, 0]
        let mut payload = Vec::new();
        payload.extend_from_slice(&2u16.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&[0xAA; 16]);
        payload.extend_from_slice(&[0xBB; 16]);
        payload.extend_from_slice(&[1, 0]);
        let out = palette(&payload, 32).unwrap();
        assert_eq!(&out[..16], &[0xBB; 16]);
        assert_eq!(&out[16..], &[0xAA; 16]);
    }

    #[test]
    fn int_varint_mode0_is_zigzag() {
        // one word: -1 -> zigzag 1
        let out = int_varint(&[0, 1], 4).unwrap();
        assert_eq!(out, (-1i32).to_le_bytes());
    }

    #[test]
    fn int_varint_mode1_deltas() {
        // two words: 10, then +5 -> 15, stored plane-transposed
        let out = int_varint(&[1, 20, 10], 8).unwrap();
        assert_eq!(out, vec![10, 15, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn int_varint_rejects_trailing_garbage() {
        assert!(int_varint(&[0, 1, 2], 4).is_err());
    }

    #[test]
    fn connected_paths_reports_unsupported() {
        assert!(matches!(
            post_process(id::CONNECTED_PATHS, &[0], 4),
            Err(HepError::UnsupportedCodec { codec: 4 })
        ));
    }
}
