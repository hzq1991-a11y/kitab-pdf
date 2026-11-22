//! `geometry/clip-paths.d512`: column-delta clip paths at 1/512 pt.
//!
//! ```text
//! pathCount: varint
//! per path:  parent: zigzag (i64, -1 = none, else < own index)
//!            fillRule: u8 (0 = nonzero, 1 = evenodd)
//!            edgeCount: varint
//! then:      4 x varint column byte lengths
//!            4 columns of zigzag-varint deltas; column j holds one component of
//!            [x0, y0, x1, y1] per edge, delta-coded against the previous edge
//! ```
//!
//! Measurements on real archives (spec 02 addendum): the four columns are *not* fixed
//! width — a column of 12 edges occupied 26 bytes, so each component is a varint chain.
//! Coordinates are 1/512 pt fixed point; the accumulated value is the integer.

use crate::error::HepError;
use crate::varint::Reader;

/// Fixed-point scale of `clip-paths.d512` coordinates.
pub const D512_SCALE: f32 = 1.0 / 512.0;

/// Fill rule of a clip path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    /// Non-zero winding.
    NonZero,
    /// Even-odd.
    EvenOdd,
}

impl FillRule {
    fn from_byte(byte: u8) -> Result<Self, HepError> {
        match byte {
            0 => Ok(Self::NonZero),
            1 => Ok(Self::EvenOdd),
            other => Err(HepError::InvalidValue {
                section: "clip-paths",
                detail: format!("fillRule {other}"),
            }),
        }
    }
}

/// One clip path: an index range into [`ClipPaths::edges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipPath {
    /// Index of the parent path, which is always `<` this path's index.
    pub parent: Option<u32>,
    /// Winding rule.
    pub fill_rule: FillRule,
    /// First edge in [`ClipPaths::edges`].
    pub first_edge: u32,
    /// Number of edges.
    pub edge_count: u32,
}

/// All clip paths of a document, with edges reconstructed from the delta columns.
#[derive(Debug, Clone, Default)]
pub struct ClipPaths {
    /// Paths in file order (parents precede children).
    pub paths: Vec<ClipPath>,
    /// Edges as `[x0, y0, x1, y1]` in page units (pt).
    pub edges: Vec<[f32; 4]>,
}

impl ClipPaths {
    /// Decode a `clip-paths.d512` payload.
    pub fn parse(payload: &[u8]) -> Result<Self, HepError> {
        let mut r = Reader::new(payload, "clip-paths");
        let path_count = r.varint()? as usize;
        if path_count == 0 {
            r.expect_end()?;
            return Ok(Self::default());
        }
        let mut paths = Vec::with_capacity(path_count.min(1 << 20));
        let mut total_edges = 0u32;
        for index in 0..path_count {
            let parent_raw = r.zigzag()?;
            let parent = match parent_raw {
                -1 => None,
                p if p >= 0 => {
                    let p = u32::try_from(p).map_err(|_| HepError::InvalidValue {
                        section: "clip-paths",
                        detail: format!("parent {p} does not fit in u32"),
                    })?;
                    if p >= index as u32 {
                        return Err(HepError::InvalidValue {
                            section: "clip-paths",
                            detail: format!(
                                "path {index} references parent {p} at or after itself"
                            ),
                        });
                    }
                    Some(p)
                }
                other => {
                    return Err(HepError::InvalidValue {
                        section: "clip-paths",
                        detail: format!("parent {other} is not -1 or a valid index"),
                    });
                }
            };
            let fill_rule = FillRule::from_byte(r.u8()?)?;
            let edge_count = r.varint()?;
            total_edges = total_edges
                .checked_add(edge_count)
                .ok_or(HepError::InvalidValue {
                    section: "clip-paths",
                    detail: "edge counts overflow".to_string(),
                })?;
            paths.push(ClipPath {
                parent,
                fill_rule,
                first_edge: total_edges - edge_count,
                edge_count,
            });
        }

        // All four column byte lengths come first, then the four delta chains.
        let lengths = [r.varint()?, r.varint()?, r.varint()?, r.varint()?];
        let mut columns: [Vec<i32>; 4] = Default::default();
        for (column, byte_len) in columns.iter_mut().zip(lengths) {
            let raw = r.bytes(byte_len as usize)?;
            let mut cr = Reader::new(raw, "clip-paths");
            column.reserve(total_edges as usize);
            for _ in 0..total_edges {
                let value = cr.zigzag()?;
                column.push(i32::try_from(value).map_err(|_| HepError::InvalidValue {
                    section: "clip-paths",
                    detail: format!("coordinate delta {value} does not fit in i32"),
                })?);
            }
            cr.expect_end()?;
        }
        r.expect_end()?;

        for column in columns.iter_mut() {
            let mut acc = 0i32;
            for value in column.iter_mut() {
                acc = acc.wrapping_add(*value);
                *value = acc;
            }
        }
        let mut edges = Vec::with_capacity(total_edges as usize);
        for i in 0..total_edges as usize {
            edges.push([
                columns[0][i] as f32 * D512_SCALE,
                columns[1][i] as f32 * D512_SCALE,
                columns[2][i] as f32 * D512_SCALE,
                columns[3][i] as f32 * D512_SCALE,
            ]);
        }
        Ok(Self { paths, edges })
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

    fn column_bytes(values: &[i64]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for value in values {
            zigzag(&mut bytes, *value);
        }
        bytes
    }

    fn write_columns(out: &mut Vec<u8>, columns: [&[i64]; 4]) {
        let bodies: Vec<Vec<u8>> = columns.iter().map(|c| column_bytes(c)).collect();
        for body in &bodies {
            varint(out, body.len() as u32);
        }
        for body in &bodies {
            out.extend_from_slice(body);
        }
    }

    #[test]
    fn decodes_single_square() {
        // One path, parent -1, nonzero, 4 edges forming a unit square.
        let mut p = Vec::new();
        varint(&mut p, 1); // pathCount
        zigzag(&mut p, -1);
        p.push(0); // fillRule
        varint(&mut p, 4); // edgeCount
        // Columns hold deltas; prefix sums give the vertex stream:
        // x0: 0, 512, 512, 0   y0: 0, 0, 512, 512
        // x1: 512, 512, 0, 0   y1: 0, 512, 512, 0
        write_columns(
            &mut p,
            [
                &[0, 512, 0, -512],
                &[0, 0, 512, 0],
                &[512, 0, -512, 0],
                &[0, 512, 0, -512],
            ],
        );
        let clips = ClipPaths::parse(&p).unwrap();
        assert_eq!(clips.paths.len(), 1);
        assert_eq!(clips.paths[0].fill_rule, FillRule::NonZero);
        assert_eq!(clips.paths[0].edge_count, 4);
        assert_eq!(clips.edges.len(), 4);
        assert_eq!(clips.edges[0], [0.0, 0.0, 1.0, 0.0]);
        assert_eq!(clips.edges[1], [1.0, 0.0, 1.0, 1.0]);
        assert_eq!(clips.edges[3], [0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn rejects_column_with_wrong_value_count() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        zigzag(&mut p, -1);
        p.push(0);
        varint(&mut p, 1); // one edge
        write_columns(&mut p, [&[0, 0], &[0], &[0], &[0]]); // first column has one too many
        assert!(matches!(
            ClipPaths::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_parent_cycles() {
        let mut p = Vec::new();
        varint(&mut p, 2);
        zigzag(&mut p, -1);
        p.push(0);
        varint(&mut p, 0);
        zigzag(&mut p, 1); // parent == own index
        p.push(0);
        varint(&mut p, 0);
        for _ in 0..4 {
            varint(&mut p, 0);
        }
        assert!(matches!(
            ClipPaths::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }
}
