//! Text sections: glyph outlines, instances and per-instance colours.
//!
//! Layouts verified against HEPR's `hepTextSections.js`. Coordinates are glyph design
//! units (typically 1/1000 em); an instance maps them to page space with
//! `p = (a*x + c*y + e, b*x + d*y + f)`, where `[a, b, c, d]` already folds in the
//! font size (a 10.7 pt run stores `a = 0.0107`).
//!
//! ```text
//! text-instance-a.f32bs   u32 words: byte-shuffled, XOR-delta chain, then f32
//!                         -> [a, b, c, d] per instance
//! text-instance-glyphs.u16  u16/u32 LE glyph index per instance
//! text-instance-ef.pd512  three varint columns (f, advance, jump) with an
//!                         advance model predicting each step from the previous
//!                         instance's `a` and glyph
//! text-instance-c.rgba8   u8 x 4 colour per instance
//! text-glyph-meta-a.f32   [segmentStart, segmentCount, inkMinU, inkMinV] per glyph
//! text-glyph-meta-b.f32   [inkMaxU, inkMaxV, 0, 0] per glyph
//! text-glyph-segments.cq16  quantized quadratic/line segments (see below)
//! ```

pub mod instances;

pub use instances::{AdvanceModel, TextInstances};

use crate::container::HepFile;
use crate::error::HepError;
use crate::scene::manifest::{Manifest, TextSegmentsDesc};
use crate::varint::Reader;

/// One outline segment: start/control in `a`, end plus type in `b`.
///
/// `b[2]` is 1 for a quadratic curve (control point used) and 0 for a line, matching
/// HEPR's `[x1, y1, type, 0]` layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// `[x0, y0, cx, cy]` in design units.
    pub a: [f32; 4],
    /// `[x1, y1, type, 0]` in design units.
    pub b: [f32; 4],
}

impl Segment {
    /// Whether the segment is a quadratic curve.
    pub fn is_quadratic(&self) -> bool {
        self.b[2] != 0.0
    }
}

/// Glyph outline segments plus the quantization grid they decode through.
#[derive(Debug, Clone, Default)]
pub struct GlyphSegments {
    /// Per-axis minimum of the quantization grid.
    pub min: [f32; 2],
    /// Per-axis maximum of the quantization grid.
    pub max: [f32; 2],
    /// Segments in glyph order (see [`GlyphMeta`] for the per-glyph ranges).
    pub segments: Vec<Segment>,
}

impl GlyphSegments {
    /// Decode `geometry/text-glyph-segments.cq16`.
    pub fn parse(payload: &[u8], desc: &TextSegmentsDesc) -> Result<Self, HepError> {
        let mut r = Reader::new(payload, "text-glyph-segments");
        let count = r.varint()? as usize;
        if count as u32 != desc.segment_count {
            return Err(HepError::InvalidValue {
                section: "text-glyph-segments",
                detail: format!("{count} segments, manifest says {}", desc.segment_count),
            });
        }
        let bitset_len = count.div_ceil(8);
        let quadratic = r.bytes(bitset_len)?.to_vec();
        let control = r.bytes(bitset_len)?.to_vec();
        let lengths = [
            r.varint()?,
            r.varint()?,
            r.varint()?,
            r.varint()?,
            r.varint()?,
            r.varint()?,
        ];
        let mut columns: [Vec<i64>; 6] = Default::default();
        // Columns 0..3 hold one value per segment; 4/5 only for control-carrying ones.
        for (index, column) in columns.iter_mut().enumerate() {
            let raw = r.bytes(lengths[index] as usize)?;
            let mut reader = Reader::new(raw, "text-glyph-segments");
            let expected = if index < 4 { count } else { 0 };
            column.reserve(expected);
            if index < 4 {
                for _ in 0..count {
                    column.push(reader.zigzag()?);
                }
            } else {
                while reader.remaining() > 0 {
                    column.push(reader.zigzag()?);
                }
            }
            reader.expect_end()?;
        }
        r.expect_end()?;

        let min = desc.quantization_min;
        let max = desc.quantization_max;
        let mut segments = Vec::with_capacity(count);
        let (mut previous_x, mut previous_y) = (0i32, 0i32);
        let mut control_index = 0usize;
        for index in 0..count {
            let is_quadratic = bit(&quadratic, index);
            let has_control = bit(&control, index);
            if is_quadratic && !has_control {
                return Err(HepError::InvalidValue {
                    section: "text-glyph-segments",
                    detail: format!("segment {index} is quadratic without a control point"),
                });
            }
            let sx = previous_x + columns[0][index] as i32;
            let sy = previous_y + columns[1][index] as i32;
            let ex = sx + columns[2][index] as i32;
            let ey = sy + columns[3][index] as i32;
            for value in [sx, sy, ex, ey] {
                if !(0..=65535).contains(&value) {
                    return Err(HepError::InvalidValue {
                        section: "text-glyph-segments",
                        detail: format!("segment {index} leaves the quantization grid"),
                    });
                }
            }
            let (cx, cy) = if has_control {
                let cx = ((sx + ex) >> 1)
                    + *columns[4].get(control_index).ok_or_else(|| bad_column(4))? as i32;
                let cy = ((sy + ey) >> 1)
                    + *columns[5].get(control_index).ok_or_else(|| bad_column(5))? as i32;
                control_index += 1;
                (cx, cy)
            } else {
                (ex, ey)
            };
            segments.push(Segment {
                a: [
                    dequantize(sx, min[0], max[0]),
                    dequantize(sy, min[1], max[1]),
                    dequantize(cx, min[0], max[0]),
                    dequantize(cy, min[1], max[1]),
                ],
                b: [
                    dequantize(ex, min[0], max[0]),
                    dequantize(ey, min[1], max[1]),
                    if is_quadratic { 1.0 } else { 0.0 },
                    0.0,
                ],
            });
            previous_x = ex;
            previous_y = ey;
        }
        if control_index != columns[4].len() || control_index != columns[5].len() {
            return Err(bad_column(4));
        }
        Ok(Self { min, max, segments })
    }
}

fn bad_column(index: usize) -> HepError {
    HepError::InvalidValue {
        section: "text-glyph-segments",
        detail: format!("column {index} has a different number of control values"),
    }
}

fn bit(bits: &[u8], index: usize) -> bool {
    bits[index >> 3] & (1 << (index & 7)) != 0
}

/// Dequantize one u16 grid value: `min + q/65535 * (max-min)`; a degenerate axis maps
/// everything to `min`.
pub fn dequantize_u16(q: u16, min: f32, max: f32) -> f32 {
    dequantize(i32::from(q), min, max)
}

/// `dec = min + q/65535 * (max-min)`; a degenerate axis maps everything to `min`.
fn dequantize(q: i32, min: f32, max: f32) -> f32 {
    let range = max - min;
    if range.abs() <= 1e-20 {
        return min;
    }
    min + (q as f32 / 65535.0) * range
}

/// Per-glyph outline range and ink box.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GlyphMeta {
    /// First segment of the glyph.
    pub segment_start: u32,
    /// Number of segments.
    pub segment_count: u32,
    /// Ink box minimum in design units.
    pub ink_min: [f32; 2],
    /// Ink box maximum in design units.
    pub ink_max: [f32; 2],
}

/// Everything needed to draw the text of a document.
#[derive(Debug, Clone, Default)]
pub struct Text {
    /// Placed glyph instances.
    pub instances: TextInstances,
    /// Per-instance RGBA colour.
    pub colors: Vec<[u8; 4]>,
    /// Glyph outlines.
    pub segments: GlyphSegments,
    /// Per-glyph metadata, indexed by glyph id.
    pub glyphs: Vec<GlyphMeta>,
}

impl Text {
    /// Load the text sections of `file`.
    pub fn load(file: &HepFile<'_>, manifest: &Manifest) -> Result<Option<Self>, HepError> {
        let Some(desc) = &manifest.text_instances else {
            return Ok(None);
        };
        let instances = TextInstances::load(file, manifest, desc)?;
        if instances.count == 0 {
            return Ok(Some(Self::default()));
        }
        let colors = load_colors(file, manifest, instances.count)?;
        let glyphs = load_glyph_meta(file, manifest)?;
        let segments = match &manifest.text_glyph_segments {
            Some(segments) => GlyphSegments::parse(&file.read(&segments.file)?, segments)?,
            None => GlyphSegments::default(),
        };
        Ok(Some(Self {
            instances,
            colors,
            segments,
            glyphs,
        }))
    }
}

fn load_colors(
    file: &HepFile<'_>,
    manifest: &Manifest,
    count: usize,
) -> Result<Vec<[u8; 4]>, HepError> {
    let Some(texture) = manifest
        .textures
        .iter()
        .find(|t| t.name == "text-instance-c")
    else {
        return Ok(vec![[0, 0, 0, 255]; count]);
    };
    let bytes = file.read(&texture.file)?;
    let expected = count * 4;
    if bytes.len() < expected {
        return Err(HepError::InvalidValue {
            section: "text-instance-c",
            detail: format!("{} bytes for {count} instances", bytes.len()),
        });
    }
    Ok(bytes[..expected]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect())
}

fn load_glyph_meta(file: &HepFile<'_>, manifest: &Manifest) -> Result<Vec<GlyphMeta>, HepError> {
    let read_tex = |name: &str| -> Result<Option<Vec<f32>>, HepError> {
        let Some(texture) = manifest.textures.iter().find(|t| t.name == name) else {
            return Ok(None);
        };
        let bytes = file.read(&texture.file)?;
        if bytes.len() % 4 != 0 {
            return Err(HepError::InvalidValue {
                section: "text-glyph-meta",
                detail: format!("{name}: {} bytes is not a multiple of 4", bytes.len()),
            });
        }
        Ok(Some(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        ))
    };
    let Some(a) = read_tex("text-glyph-meta-a")? else {
        return Ok(Vec::new());
    };
    let count = a.len() / 4;
    let b = read_tex("text-glyph-meta-b")?.unwrap_or_default();
    let mut glyphs = Vec::with_capacity(count);
    for index in 0..count {
        let base = index * 4;
        glyphs.push(GlyphMeta {
            segment_start: a[base] as u32,
            segment_count: a[base + 1] as u32,
            ink_min: [a[base + 2], a[base + 3]],
            ink_max: if b.len() >= base + 4 {
                [b[base], b[base + 1]]
            } else {
                [0.0, 0.0]
            },
        });
    }
    Ok(glyphs)
}

/// Re-export so callers can name the descriptor type.
pub use crate::scene::manifest::TextureDesc;

/// Decode a byte-shuffled XOR-delta `u32` array into `f32` values.
///
/// Wire layout: all lane-0 bytes first, then lane 1..3; then an XOR delta chain over
/// the 32-bit words. Used by `text-instance-a` and the raster matrix block.
pub fn decode_xor_delta_byte_shuffled_f32(
    bytes: &[u8],
    words: usize,
) -> Result<Vec<f32>, HepError> {
    if bytes.len() < words * 4 {
        return Err(HepError::InvalidValue {
            section: "text-instance-a",
            detail: format!("{} bytes for {words} words", bytes.len()),
        });
    }
    let mut out = Vec::with_capacity(words);
    let mut previous = 0u32;
    for index in 0..words {
        let mut word = 0u32;
        for lane in 0..4 {
            word |= u32::from(bytes[lane * words + index]) << (8 * lane as u32);
        }
        let value = word ^ previous;
        previous = value;
        out.push(f32::from_bits(value));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequantizes_linear_grid() {
        assert!((dequantize(0, -3.0, 1568.0) + 3.0).abs() < 1e-6);
        assert!((dequantize(65535, 0.0, 1.0) - 1.0).abs() < 1e-6);
        assert_eq!(dequantize(1234, 5.0, 5.0), 5.0);
    }

    #[test]
    fn decodes_shuffled_xor_float_words() {
        // two words: 1.0 then 2.0, delta-encoded and byte-shuffled
        let first = 1.0f32.to_bits();
        let second = 2.0f32.to_bits();
        let deltas = [first, second ^ first];
        let mut bytes = [0u8; 8];
        for (i, word) in deltas.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        let mut shuffled = vec![0u8; 8];
        for lane in 0..4 {
            for i in 0..2 {
                shuffled[lane * 2 + i] = bytes[i * 4 + lane];
            }
        }
        let values = decode_xor_delta_byte_shuffled_f32(&shuffled, 2).unwrap();
        assert_eq!(values, vec![1.0, 2.0]);
    }
}
