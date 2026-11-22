//! `geometry/draw-runs.varint`: the document's only source of drawing order.
//!
//! ```text
//! runCount: varint
//! per run:  flags: u8   bits 0-2 kind, bit3 clip, bit4 conditional, bit5 multiply,
//!                       bits 6-7 must be zero
//!           first: zigzag, delta against the previous run of the same kind
//!           count: varint
//!           clip index: varint      (only when bit3)
//!           condition:  varint      (only when bit4)
//! ```
//!
//! A run points at `count` consecutive primitives of its kind, starting at `first`.

use crate::error::HepError;
use crate::varint::Reader;

/// What a run draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// Filled path.
    Fill,
    /// Stroked path.
    Stroke,
    /// Text instance.
    Text,
    /// Raster layer.
    Raster,
    /// Gradient-filled path.
    GradientFill,
    /// Gradient-stroked path.
    GradientStroke,
}

impl RunKind {
    fn from_bits(bits: u8) -> Result<Self, HepError> {
        Ok(match bits {
            0 => Self::Fill,
            1 => Self::Stroke,
            2 => Self::Text,
            3 => Self::Raster,
            4 => Self::GradientFill,
            5 => Self::GradientStroke,
            other => {
                return Err(HepError::InvalidValue {
                    section: "draw-runs",
                    detail: format!("kind {other} is outside 0..=5"),
                });
            }
        })
    }

    /// Number of distinct kinds (used for the per-kind delta table).
    pub const COUNT: usize = 6;

    fn index(self) -> usize {
        match self {
            Self::Fill => 0,
            Self::Stroke => 1,
            Self::Text => 2,
            Self::Raster => 3,
            Self::GradientFill => 4,
            Self::GradientStroke => 5,
        }
    }
}

/// One draw run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawRun {
    /// What is drawn.
    pub kind: RunKind,
    /// First primitive index of this kind.
    pub first: u32,
    /// How many consecutive primitives.
    pub count: u32,
    /// Clip path index, when the run carries its own clip.
    pub clip: Option<u32>,
    /// Visibility condition, when the run is conditional (OCG).
    pub conditional: Option<u32>,
    /// Whether the run multiplies into the backdrop.
    pub multiply: bool,
}

/// All runs of a document.
#[derive(Debug, Clone, Default)]
pub struct DrawRuns {
    /// Runs in drawing order.
    pub runs: Vec<DrawRun>,
}

impl DrawRuns {
    /// Decode a `draw-runs.varint` payload.
    pub fn parse(payload: &[u8]) -> Result<Self, HepError> {
        let mut r = Reader::new(payload, "draw-runs");
        let run_count = r.varint()? as usize;
        let mut runs = Vec::with_capacity(run_count.min(1 << 22));
        let mut previous = [0i64; RunKind::COUNT];
        for index in 0..run_count {
            let flags = r.u8()?;
            if flags & 0b1100_0000 != 0 {
                return Err(HepError::InvalidValue {
                    section: "draw-runs",
                    detail: format!("run {index} sets reserved flag bits (flags {flags:#04x})"),
                });
            }
            let kind = RunKind::from_bits(flags & 0b111)?;
            let delta = r.zigzag()?;
            let first = previous[kind.index()] + delta;
            if first < 0 || first > u32::MAX as i64 {
                return Err(HepError::InvalidValue {
                    section: "draw-runs",
                    detail: format!("run {index} resolves to first {first}"),
                });
            }
            previous[kind.index()] = first;
            let count = r.varint()?;
            let clip = if flags & 0b0000_1000 != 0 {
                Some(r.varint()?)
            } else {
                None
            };
            let conditional = if flags & 0b0001_0000 != 0 {
                Some(r.varint()?)
            } else {
                None
            };
            runs.push(DrawRun {
                kind,
                first: first as u32,
                count,
                clip,
                conditional,
                multiply: flags & 0b0010_0000 != 0,
            });
        }
        r.expect_end()?;
        Ok(Self { runs })
    }

    /// Total primitives referenced across all runs.
    pub fn primitive_span(&self) -> u64 {
        self.runs
            .iter()
            .map(|run| u64::from(run.first) + u64::from(run.count))
            .max()
            .unwrap_or(0)
    }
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
    fn decodes_mixed_runs() {
        let mut p = Vec::new();
        varint(&mut p, 3);
        // raster (kind 3) at 0, count 1, clip flag
        p.push(0b0000_1011);
        zigzag(&mut p, 0);
        varint(&mut p, 1);
        varint(&mut p, 2); // clip index
        // text at 0 (own delta), count 53
        p.push(0b0000_0010);
        zigzag(&mut p, 0);
        varint(&mut p, 53);
        // raster at 1 (delta against previous raster first=0)
        p.push(0b0000_0011);
        zigzag(&mut p, 1);
        varint(&mut p, 3);
        let runs = DrawRuns::parse(&p).unwrap();
        assert_eq!(runs.runs.len(), 3);
        assert_eq!(runs.runs[0].kind, RunKind::Raster);
        assert_eq!(runs.runs[0].clip, Some(2));
        assert_eq!(runs.runs[1].kind, RunKind::Text);
        assert_eq!(runs.runs[1].count, 53);
        assert_eq!(runs.runs[2].first, 1);
        assert_eq!(runs.primitive_span(), 53);
    }

    #[test]
    fn rejects_reserved_flag_bits() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        p.push(0b0100_0000);
        zigzag(&mut p, 0);
        varint(&mut p, 1);
        assert!(matches!(
            DrawRuns::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_bad_kind() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        p.push(0b0000_0110);
        zigzag(&mut p, 0);
        varint(&mut p, 1);
        assert!(matches!(
            DrawRuns::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut p = Vec::new();
        varint(&mut p, 0);
        p.push(0);
        assert!(matches!(
            DrawRuns::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }
}
