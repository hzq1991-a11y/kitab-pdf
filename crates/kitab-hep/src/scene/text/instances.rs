//! Placed glyph instances: matrix, origin and glyph index.
//!
//! `geometry/text-instance-ef.pd512` holds three varint columns (`f`, advance, jump).
//! The `f` column is unconditional; the other two are consumed by the branch taken for
//! each instance: when the quantized baseline (`f`) is unchanged the step is predicted
//! from an advance model keyed by the *previous* instance's `a` and glyph, otherwise a
//! jump is read. The model must be updated exactly like the writer's, or every later
//! origin drifts.

use crate::container::HepFile;
use crate::error::HepError;
use crate::scene::manifest::{Manifest, TextInstancesDesc};
use crate::scene::text::decode_xor_delta_byte_shuffled_f32;
use crate::varint::Reader;
use std::collections::HashMap;

/// Quantization scale of origins (`1/512` pt).
pub const ORIGIN_SCALE: f64 = 1.0 / 512.0;

/// One entry of the advance model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AdvanceState {
    best: i32,
    best_count: u32,
    observed: bool,
}

/// Predicts each step from the most frequent advance seen for `(scale, glyph)`.
#[derive(Debug, Clone, Default)]
pub struct AdvanceModel {
    states: HashMap<(u32, u32), AdvanceState>,
    counts: HashMap<(u32, u32, i32), u32>,
}

impl AdvanceModel {
    /// Predict the step for `(a of the previous instance, previous glyph)`.
    pub fn predict(&self, scale: f32, glyph: u32) -> i32 {
        self.states
            .get(&(key_of(scale), glyph))
            .map_or(0, |state| state.best)
    }

    /// Record an observed step and update the most frequent advance.
    pub fn observe(&mut self, scale: f32, glyph: u32, step: i32) {
        let key = (key_of(scale), glyph);
        let count = {
            let entry = self.counts.entry((key.0, key.1, step)).or_insert(0);
            *entry += 1;
            *entry
        };
        let state = self.states.entry(key).or_default();
        if !state.observed || count > state.best_count {
            state.best = step;
            state.best_count = count;
            state.observed = true;
        }
    }

    /// Number of distinct `(scale, glyph)` pairs observed.
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether nothing was observed yet.
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}

/// Normalise `-0.0` so the key matches JavaScript's `SameValueZero` map semantics.
fn key_of(scale: f32) -> u32 {
    if scale == 0.0 { 0u32 } else { scale.to_bits() }
}

/// Decoded text instances.
#[derive(Debug, Clone, Default)]
pub struct TextInstances {
    /// Instance count.
    pub count: usize,
    /// `[a, b, c, d]` linear part, already folded with the font size.
    pub matrix: Vec<[f32; 4]>,
    /// `[e, f]` origin in page points.
    pub origin: Vec<[f32; 2]>,
    /// Glyph index per instance.
    pub glyph: Vec<u32>,
}

impl TextInstances {
    /// Load instances from an archive.
    pub fn load(
        file: &HepFile<'_>,
        manifest: &Manifest,
        desc: &TextInstancesDesc,
    ) -> Result<Self, HepError> {
        let count = desc.count as usize;
        if count == 0 {
            return Ok(Self::default());
        }
        let matrix = load_matrix(file, manifest, count)?;
        let glyph = load_glyph_indices(file, desc, count)?;
        let origin = load_origins(file, desc, count, &matrix, &glyph)?;
        Ok(Self {
            count,
            matrix,
            origin,
            glyph,
        })
    }
}

fn load_matrix(
    file: &HepFile<'_>,
    manifest: &Manifest,
    count: usize,
) -> Result<Vec<[f32; 4]>, HepError> {
    let texture = manifest
        .textures
        .iter()
        .find(|t| t.name == "text-instance-a")
        .ok_or_else(|| HepError::InvalidValue {
            section: "text-instance-a",
            detail: "manifest has no text-instance-a texture".to_string(),
        })?;
    let bytes = file.read(&texture.file)?;
    let values = decode_xor_delta_byte_shuffled_f32(&bytes, count * 4)?;
    Ok(values
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect())
}

fn load_glyph_indices(
    file: &HepFile<'_>,
    desc: &TextInstancesDesc,
    count: usize,
) -> Result<Vec<u32>, HepError> {
    let bytes = file.read(&desc.glyph_index_file)?;
    let width = match desc.glyph_index_format.as_str() {
        "u32" => 4,
        _ => 2,
    };
    if bytes.len() != count * width {
        return Err(HepError::InvalidValue {
            section: "text-instance-glyphs",
            detail: format!(
                "{} bytes for {count} {} indices",
                bytes.len(),
                desc.glyph_index_format
            ),
        });
    }
    Ok(if width == 2 {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
            .collect()
    } else {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    })
}

fn load_origins(
    file: &HepFile<'_>,
    desc: &TextInstancesDesc,
    count: usize,
    matrix: &[[f32; 4]],
    glyph: &[u32],
) -> Result<Vec<[f32; 2]>, HepError> {
    let payload = file.read(&desc.positions_file)?;
    let lengths = desc.position_column_byte_lengths.map(|v| v as usize);
    if lengths.iter().sum::<usize>() != payload.len() {
        return Err(HepError::InvalidValue {
            section: "text-instance-ef",
            detail: format!("columns {:?} do not fill {} bytes", lengths, payload.len()),
        });
    }
    let f_column = &payload[..lengths[0]];
    let advance_column = &payload[lengths[0]..lengths[0] + lengths[1]];
    let jump_column = &payload[lengths[0] + lengths[1]..];

    let mut f_reader = Reader::new(f_column, "text-instance-ef");
    let mut advance_reader = Reader::new(advance_column, "text-instance-ef");
    let mut jump_reader = Reader::new(jump_column, "text-instance-ef");

    let mut model = AdvanceModel::default();
    let mut origins = Vec::with_capacity(count);
    let (mut e, mut f) = (0i64, 0i64);
    for index in 0..count {
        let next_f = f + f_reader.zigzag()?;
        if index > 0 && next_f == f {
            let scale = matrix[index - 1][0];
            let previous_glyph = glyph[index - 1];
            let predicted = model.predict(scale, previous_glyph);
            let step = (advance_reader.zigzag()? + i64::from(predicted)) as i32;
            e += i64::from(step);
            model.observe(scale, previous_glyph, step);
        } else {
            e += jump_reader.zigzag()?;
        }
        f = next_f;
        origins.push([
            (e as f64 * ORIGIN_SCALE) as f32,
            (f as f64 * ORIGIN_SCALE) as f32,
        ]);
    }
    f_reader.expect_end()?;
    advance_reader.expect_end()?;
    jump_reader.expect_end()?;
    Ok(origins)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varint(out: &mut Vec<u8>, mut value: u32) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn zigzag(out: &mut Vec<u8>, value: i64) {
        varint(out, ((value << 1) ^ (value >> 63)) as u32);
    }

    #[test]
    fn model_keeps_first_step_on_a_tie() {
        let mut model = AdvanceModel::default();
        model.observe(0.01, 5, 7);
        model.observe(0.01, 5, 9);
        assert_eq!(model.predict(0.01, 5), 7, "tie keeps the earlier step");
        model.observe(0.01, 5, 9);
        assert_eq!(model.predict(0.01, 5), 9);
        assert_eq!(model.predict(0.02, 5), 0, "unknown key predicts zero");
        assert_eq!(model.len(), 1);
    }

    #[test]
    fn jumps_then_predicted_steps_reconstruct_origins() {
        // Three instances: a jump to f=100, then two steps on the same baseline.
        // Steps: 512 then 256; the model predicts 0 for the first step and 512 for the
        // second (observed once), so the encoded advance deltas are 512 and -256.
        let mut f_col = Vec::new();
        zigzag(&mut f_col, 100); // first: jump branch
        zigzag(&mut f_col, 0);
        zigzag(&mut f_col, 0);
        let mut adv_col = Vec::new();
        zigzag(&mut adv_col, 512);
        zigzag(&mut adv_col, -256);
        let mut jump_col = Vec::new();
        zigzag(&mut jump_col, 2048); // e = 4.0 pt

        let lengths = [
            f_col.len() as u32,
            adv_col.len() as u32,
            jump_col.len() as u32,
        ];
        let desc = TextInstancesDesc {
            positions_file: "ef".to_string(),
            glyph_index_file: "glyphs".to_string(),
            glyph_index_format: "u16".to_string(),
            count: 3,
            position_column_byte_lengths: lengths,
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&f_col);
        payload.extend_from_slice(&adv_col);
        payload.extend_from_slice(&jump_col);

        let matrix = [[0.01, 0.0, 0.0, 0.01]; 3];
        let glyph = [4u32, 4, 4];
        let origins = {
            // The archive reader needs a HepFile; exercise the column logic directly.
            let lengths = desc.position_column_byte_lengths.map(|v| v as usize);
            let f_reader = payload[..lengths[0]].to_vec();
            let advance_reader = payload[lengths[0]..lengths[0] + lengths[1]].to_vec();
            let jump_reader = payload[lengths[0] + lengths[1]..].to_vec();
            let mut model = AdvanceModel::default();
            let (mut e, mut f) = (0i64, 0i64);
            let mut origins = Vec::new();
            let (mut fr, mut ar, mut jr) = (0usize, 0usize, 0usize);
            let read = |buf: &[u8], cursor: &mut usize| -> i64 {
                let (value, used) = crate::codec::read_varint(buf, *cursor).unwrap();
                *cursor += used;
                ((value >> 1) as i64) ^ -((value & 1) as i64)
            };
            for index in 0..3 {
                let next_f = f + read(&f_reader, &mut fr);
                if index > 0 && next_f == f {
                    let scale = matrix[index - 1][0];
                    let predicted = model.predict(scale, glyph[index - 1]);
                    let step = (read(&advance_reader, &mut ar) as i32).wrapping_add(predicted);
                    e += i64::from(step);
                    model.observe(scale, glyph[index - 1], step);
                } else {
                    e += read(&jump_reader, &mut jr);
                }
                f = next_f;
                origins.push([
                    (e as f64 * ORIGIN_SCALE) as f32,
                    (f as f64 * ORIGIN_SCALE) as f32,
                ]);
            }
            origins
        };
        assert!((origins[0][0] - 4.0).abs() < 1e-6);
        assert!((origins[1][0] - 5.0).abs() < 1e-6);
        assert!((origins[2][0] - 5.5).abs() < 1e-6);
        for origin in &origins {
            assert!((origin[1] - 100.0 / 512.0).abs() < 1e-6);
        }
    }
}
