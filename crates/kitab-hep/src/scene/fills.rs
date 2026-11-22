//! Filled paths: `textures/fill-path-meta-{a,b,c}` plus the quantized segment columns.
//!
//! One fill path record is three `vec4` values (spec `docs/hep-fill-stroke-format.md` §2.2):
//!
//! ```text
//! meta-a = [segmentStart, segmentCount, minX, minY]
//! meta-b = [maxX, maxY, r, g]
//! meta-c = [fillRule, hasCompanionStroke, b, alpha]
//! ```
//!
//! Segments live in `fill-primitives-a/b`, a `uint16-range-delta-columns` envelope: four
//! channels, each a zigzag-varint delta chain of u16 grid values, dequantized with the
//! per-channel range the manifest declares. Segment `b[2]` is 0 for a line and 1 for a
//! quadratic curve; a subpath ends with an explicit closing line segment.

use crate::container::HepFile;
use crate::error::HepError;
use crate::scene::manifest::{Manifest, TextureDesc};
use crate::scene::text::Segment;

use crate::scene::clip::FillRule;

impl FillRule {
    fn from_value(value: f32) -> Self {
        if value as i32 == 1 {
            Self::EvenOdd
        } else {
            Self::NonZero
        }
    }
}

/// One filled path: a segment range plus its paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FillPath {
    /// First segment of this path.
    pub segment_start: u32,
    /// Number of segments.
    pub segment_count: u32,
    /// Clip-intersected bounds `[min_x, min_y, max_x, max_y]`, for culling.
    pub bounds: [f32; 4],
    /// Straight (non-premultiplied) RGBA in `0..=1`.
    pub color: [f32; 4],
    /// Winding rule.
    pub fill_rule: FillRule,
    /// Whether the document also strokes this path with the companion stroke style.
    pub has_companion_stroke: bool,
}

/// All filled paths of a document.
#[derive(Debug, Clone, Default)]
pub struct Fills {
    /// Path records.
    pub paths: Vec<FillPath>,
    /// Segments, indexed by [`FillPath::segment_start`].
    pub segments: Vec<Segment>,
}

impl Fills {
    /// Load fills from `file`, if the document has any.
    pub fn load(file: &HepFile<'_>, manifest: &Manifest) -> Result<Option<Self>, HepError> {
        if manifest.scene.fill_path_count == 0 {
            return Ok(None);
        }
        let meta_a = read_f32_texture(file, manifest, "fill-path-meta-a")?;
        let meta_b = read_f32_texture(file, manifest, "fill-path-meta-b")?;
        let meta_c = read_f32_texture(file, manifest, "fill-path-meta-c")?;
        let count = manifest.scene.fill_path_count as usize;
        check_len("fill-path-meta-a", &meta_a, count * 4)?;
        check_len("fill-path-meta-b", &meta_b, count * 4)?;
        check_len("fill-path-meta-c", &meta_c, count * 4)?;

        let mut paths = Vec::with_capacity(count);
        for index in 0..count {
            let offset = index * 4;
            paths.push(FillPath {
                segment_start: meta_a[offset] as u32,
                segment_count: meta_a[offset + 1] as u32,
                bounds: [
                    meta_a[offset + 2],
                    meta_a[offset + 3],
                    meta_b[offset],
                    meta_b[offset + 1],
                ],
                color: [
                    meta_b[offset + 2],
                    meta_b[offset + 3],
                    meta_c[offset + 2],
                    meta_c[offset + 3],
                ],
                fill_rule: FillRule::from_value(meta_c[offset]),
                has_companion_stroke: meta_c[offset + 1] != 0.0,
            });
        }

        let primitives_a = read_q16dc_texture(file, manifest, "fill-primitives-a")?;
        let primitives_b = read_q16dc_texture(file, manifest, "fill-primitives-b")?;
        let segments_count = manifest.scene.fill_segment_count as usize;
        check_len("fill-primitives-a", &primitives_a, segments_count * 4)?;
        check_len("fill-primitives-b", &primitives_b, segments_count * 4)?;
        let mut segments = Vec::with_capacity(segments_count);
        for index in 0..segments_count {
            let offset = index * 4;
            segments.push(Segment {
                a: [
                    primitives_a[offset],
                    primitives_a[offset + 1],
                    primitives_a[offset + 2],
                    primitives_a[offset + 3],
                ],
                b: [
                    primitives_b[offset],
                    primitives_b[offset + 1],
                    primitives_b[offset + 2],
                    primitives_b[offset + 3],
                ],
            });
        }
        Ok(Some(Self { paths, segments }))
    }

    /// Segments of one path.
    pub fn path_segments(&self, path: &FillPath) -> &[Segment] {
        let start = path.segment_start as usize;
        let end = start.saturating_add(path.segment_count as usize);
        self.segments.get(start..end).unwrap_or(&[])
    }
}

fn check_len(section: &'static str, values: &[f32], expected: usize) -> Result<(), HepError> {
    if values.len() < expected {
        return Err(HepError::InvalidValue {
            section,
            detail: format!("{} values for {expected} expected", values.len()),
        });
    }
    Ok(())
}

fn texture<'a>(manifest: &'a Manifest, name: &str) -> Result<&'a TextureDesc, HepError> {
    manifest
        .textures
        .iter()
        .find(|texture| texture.name == name)
        .ok_or_else(|| HepError::InvalidValue {
            section: "fills",
            detail: format!("manifest has no {name} texture"),
        })
}

/// Read a `float32` texture, transposing `channel-major` layouts to item-major.
pub fn read_f32_texture(
    file: &HepFile<'_>,
    manifest: &Manifest,
    name: &str,
) -> Result<Vec<f32>, HepError> {
    let desc = texture(manifest, name)?;
    let bytes = file.read(&desc.file)?;
    if bytes.len() % 4 != 0 {
        return Err(HepError::InvalidValue {
            section: "fills",
            detail: format!("{name}: {} bytes is not a multiple of 4", bytes.len()),
        });
    }
    let values: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if desc.layout == "channel-major" {
        let items = values.len() / 4;
        let mut out = vec![0.0f32; values.len()];
        for channel in 0..4 {
            for item in 0..items {
                out[item * 4 + channel] = values[channel * items + item];
            }
        }
        return Ok(out);
    }
    Ok(values)
}

/// Read a `uint16-range-delta-columns` texture as item-major `f32`.
pub fn read_q16dc_texture(
    file: &HepFile<'_>,
    manifest: &Manifest,
    name: &str,
) -> Result<Vec<f32>, HepError> {
    let desc = texture(manifest, name)?;
    let bytes = file.read(&desc.file)?;
    let items = desc.logical_item_count as usize;
    let lengths: Vec<usize> = desc
        .column_byte_lengths
        .iter()
        .map(|v| *v as usize)
        .collect();
    if lengths.len() != 4 {
        return Err(HepError::InvalidValue {
            section: "fills",
            detail: format!("{name}: needs 4 column lengths"),
        });
    }
    if lengths.iter().sum::<usize>() != bytes.len() {
        return Err(HepError::InvalidValue {
            section: "fills",
            detail: format!(
                "{name}: columns {lengths:?} do not fill {} bytes",
                bytes.len()
            ),
        });
    }
    let mut out = vec![0.0f32; items * 4];
    let mut offset = 0usize;
    for channel in 0..4 {
        let column = &bytes[offset..offset + lengths[channel]];
        offset += lengths[channel];
        let min = desc.quantization_min[channel];
        let max = desc.quantization_max[channel];
        let mut previous: u16 = 0;
        let mut reader = crate::varint::Reader::new(column, "fill-primitives");
        for item in 0..items {
            let delta = reader.zigzag()?;
            previous = (i64::from(previous) + delta).rem_euclid(65536) as u16;
            let value = crate::scene::text::dequantize_u16(previous, min, max);
            out[item * 4 + channel] = value;
        }
        reader.expect_end()?;
    }
    Ok(out)
}

/// Quantize one value onto a `u16` grid: `round(clamp01((v-min)/range) * 65535)`.
///
/// A degenerate axis maps everything to 0, matching the writer.
pub fn encode_u16_range(value: f32, min: f32, max: f32) -> u16 {
    let range = max - min;
    if range.abs() <= 1e-20 {
        return 0;
    }
    let normalized = ((value - min) / range).clamp(0.0, 1.0);
    (normalized * 65535.0).round() as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_rule_maps_values() {
        assert_eq!(FillRule::from_value(0.0), FillRule::NonZero);
        assert_eq!(FillRule::from_value(1.0), FillRule::EvenOdd);
        assert_eq!(FillRule::from_value(7.0), FillRule::NonZero);
    }
}
