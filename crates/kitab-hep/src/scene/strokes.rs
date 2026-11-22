//! Stroked segments: `manifest.strokeGeometry` plus `textures/stroke-styles`.
//!
//! Two sections carry the geometry (spec `docs/hep-fill-stroke-format.md` §2.5):
//!
//! ```text
//! geometry/stroke-endpoints.csq16  4 zigzag-varint columns, chained in the integer
//!                                  domain: sx = dz + prevEndX, sy = dz + prevEndY,
//!                                  ex = dz + sx, ey = dz + sy; dequantized per channel
//! geometry/stroke-meta.bin         ceil(n/8) isQuad bitset, n x u16 style words,
//!                                  then two zigzag varints per quad control point,
//!                                  predicted from (start + end) / 2 on the ctrl grid
//! ```
//!
//! The style word packs `alpha` in the low 12 bits (`/4095`) and flags in the top 4;
//! `textures/stroke-styles.f32` holds `[halfWidth, r, g, b]` per segment (stroke width is
//! `2 * halfWidth`). Caps and joins are not stored: the producer bakes dashes into the
//! geometry, so a segment is always a single line or quadratic.

use crate::container::HepFile;
use crate::error::HepError;
use crate::scene::fills::{encode_u16_range, read_f32_texture};
use crate::scene::manifest::{Manifest, StrokeGeometryDesc};
use crate::scene::text::dequantize_u16;
use crate::varint::Reader;

/// One stroked segment with its paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StrokeSegment {
    /// Start point in page space.
    pub start: [f32; 2],
    /// End point in page space.
    pub end: [f32; 2],
    /// Control point, when [`Self::is_quad`].
    pub ctrl: [f32; 2],
    /// Whether the segment curves.
    pub is_quad: bool,
    /// Half of the stroke width in page units.
    pub half_width: f32,
    /// Straight sRGB colour in `0..=1`.
    pub color: [f32; 3],
    /// Segment opacity in `0..=1`.
    pub alpha: f32,
    /// Packed style flags (high 4 bits of the style word).
    pub flags: u8,
}

impl StrokeSegment {
    /// Whether the segment carries a clip box (bit 2 of the flags).
    pub fn has_clip(&self) -> bool {
        self.flags & 0b100 != 0
    }
}

/// All stroked segments of a document.
#[derive(Debug, Clone, Default)]
pub struct Strokes {
    /// Segments in paint order.
    pub segments: Vec<StrokeSegment>,
}

impl Strokes {
    /// Load strokes from `file`, if the document has any.
    pub fn load(file: &HepFile<'_>, manifest: &Manifest) -> Result<Option<Self>, HepError> {
        let Some(desc) = &manifest.stroke_geometry else {
            return Ok(None);
        };
        if desc.segment_count == 0 {
            return Ok(None);
        }
        let endpoints = decode_endpoints(file, desc)?;
        let meta = decode_meta(file, desc, &endpoints)?;
        let styles = read_f32_texture(file, manifest, "stroke-styles")?;
        let count = desc.segment_count as usize;
        if styles.len() < count * 4 {
            return Err(HepError::InvalidValue {
                section: "stroke-styles",
                detail: format!("{} values for {count} styles", styles.len()),
            });
        }
        let mut segments = Vec::with_capacity(count);
        for index in 0..count {
            let style = &styles[index * 4..index * 4 + 4];
            segments.push(StrokeSegment {
                start: endpoints.start[index],
                end: endpoints.end[index],
                ctrl: meta.ctrl[index],
                is_quad: meta.is_quad[index],
                half_width: style[0],
                color: [style[1], style[2], style[3]],
                alpha: meta.alpha[index],
                flags: meta.flags[index],
            });
        }
        Ok(Some(Self { segments }))
    }

    /// Segment range of one draw run, clamped to the store.
    pub fn run(&self, first: u32, count: u32) -> &[StrokeSegment] {
        let start = (first as usize).min(self.segments.len());
        let end = start
            .saturating_add(count as usize)
            .min(self.segments.len());
        &self.segments[start..end]
    }
}

struct Endpoints {
    start: Vec<[f32; 2]>,
    end: Vec<[f32; 2]>,
}

struct Meta {
    is_quad: Vec<bool>,
    alpha: Vec<f32>,
    flags: Vec<u8>,
    ctrl: Vec<[f32; 2]>,
}

fn decode_endpoints(file: &HepFile<'_>, desc: &StrokeGeometryDesc) -> Result<Endpoints, HepError> {
    let payload = file.read(&desc.endpoints_file)?;
    let lengths: Vec<usize> = desc
        .endpoint_column_byte_lengths
        .iter()
        .map(|v| *v as usize)
        .collect();
    if lengths.len() != 4 || lengths.iter().sum::<usize>() != payload.len() {
        return Err(HepError::InvalidValue {
            section: "stroke-endpoints",
            detail: format!("columns {lengths:?} do not fill {} bytes", payload.len()),
        });
    }
    let count = desc.segment_count as usize;
    let min = desc.quantization_min;
    let max = desc.quantization_max;
    let mut columns: [Vec<i64>; 4] = Default::default();
    let mut offset = 0usize;
    for (index, column) in columns.iter_mut().enumerate() {
        let bytes = &payload[offset..offset + lengths[index]];
        offset += lengths[index];
        let mut reader = Reader::new(bytes, "stroke-endpoints");
        column.reserve(count);
        for _ in 0..count {
            column.push(reader.zigzag()?);
        }
        reader.expect_end()?;
    }

    let mut start = Vec::with_capacity(count);
    let mut end = Vec::with_capacity(count);
    let (mut previous_end_x, mut previous_end_y) = (0i64, 0i64);
    for index in 0..count {
        let sx = columns[0][index] + previous_end_x;
        let sy = columns[1][index] + previous_end_y;
        let ex = columns[2][index] + sx;
        let ey = columns[3][index] + sy;
        for value in [sx, sy, ex, ey] {
            if !(0..=65535).contains(&value) {
                return Err(HepError::InvalidValue {
                    section: "stroke-endpoints",
                    detail: format!("segment {index} leaves the quantization grid"),
                });
            }
        }
        let point =
            |value: i64, channel: usize| dequantize_u16(value as u16, min[channel], max[channel]);
        start.push([point(sx, 0), point(sy, 1)]);
        end.push([point(ex, 2), point(ey, 3)]);
        previous_end_x = ex;
        previous_end_y = ey;
    }
    Ok(Endpoints { start, end })
}

fn decode_meta(
    file: &HepFile<'_>,
    desc: &StrokeGeometryDesc,
    endpoints: &Endpoints,
) -> Result<Meta, HepError> {
    let payload = file.read(&desc.meta_file)?;
    let count = desc.segment_count as usize;
    let bitset_len = count.div_ceil(8);
    let expected = bitset_len + count * 2;
    if payload.len() < expected {
        return Err(HepError::InvalidValue {
            section: "stroke-meta",
            detail: format!("{} bytes, need at least {expected}", payload.len()),
        });
    }
    let is_quad: Vec<bool> = (0..count)
        .map(|index| payload[index >> 3] & (1 << (index & 7)) != 0)
        .collect();
    let mut alpha = Vec::with_capacity(count);
    let mut flags = Vec::with_capacity(count);
    for index in 0..count {
        let offset = bitset_len + index * 2;
        let word = u16::from_le_bytes([payload[offset], payload[offset + 1]]);
        alpha.push(f32::from(word & 0x0fff) / 4095.0);
        flags.push((word >> 12) as u8);
    }
    let mut reader = Reader::new(&payload[expected..], "stroke-meta");
    let ctrl_min = desc.ctrl_quantization_min;
    let ctrl_max = desc.ctrl_quantization_max;
    let mut ctrl = endpoints.end.clone();
    for index in 0..count {
        if !is_quad[index] {
            continue;
        }
        // Prediction uses the midpoint of the decoded endpoints, re-quantized on the
        // control grid; the varints carry the difference.
        let midpoint_x = (endpoints.start[index][0] + endpoints.end[index][0]) * 0.5;
        let midpoint_y = (endpoints.start[index][1] + endpoints.end[index][1]) * 0.5;
        let predicted_x = encode_u16_range(midpoint_x, ctrl_min[0], ctrl_max[0]);
        let predicted_y = encode_u16_range(midpoint_y, ctrl_min[1], ctrl_max[1]);
        let delta_x = reader.zigzag()?;
        let delta_y = reader.zigzag()?;
        let qx = (i64::from(predicted_x) + delta_x).rem_euclid(65536) as u16;
        let qy = (i64::from(predicted_y) + delta_y).rem_euclid(65536) as u16;
        ctrl[index] = [
            dequantize_u16(qx, ctrl_min[0], ctrl_max[0]),
            dequantize_u16(qy, ctrl_min[1], ctrl_max[1]),
        ];
    }
    reader.expect_end()?;
    let decoded_curves = is_quad.iter().filter(|value| **value).count();
    if decoded_curves != desc.curve_count as usize {
        return Err(HepError::InvalidValue {
            section: "stroke-meta",
            detail: format!(
                "{decoded_curves} curves, manifest says {}",
                desc.curve_count
            ),
        });
    }
    Ok(Meta {
        is_quad,
        alpha,
        flags,
        ctrl,
    })
}
