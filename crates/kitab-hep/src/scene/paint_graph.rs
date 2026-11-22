//! `geometry/paint-graph.varint`: the transparency/group tree above the draw runs.
//!
//! Verified against HEPR's `decodeScenePaintGraph` (`dist/bundler/hepSceneSections.js`).
//! The graph is a single root list; every list is `varint count` followed by nodes.
//!
//! Node header byte: bits 0-1 kind (`0` draw, `1` group, `2` retained, `3` repeated),
//! bit 2 carries an optional-content id for draw/retained nodes. Group headers use the
//! high bits for their state: bit 3 isolated, bit 4 knockout, bit 5 bounds, bit 6 soft
//! mask, bit 7 `alphaIsShape`.
//!
//! ```text
//! draw:     header, [optional-content varint], zigzag run delta (global accumulator)
//! retained: header, [optional-content varint], page, firstCommand, count, rasterIndex
//! group:    header, blend u8, alpha f64, [alphaIsShape u8], [optional-content varint],
//!           [bounds 4 x f64], [soft mask], children list
//! repeated: header (= 3), repeatCount, group header, group state, draw header,
//!           zigzag first-run delta -> expands to `repeatCount` single-draw groups
//! mask:     flags u8, [transfer f32 count], [backdrop 3 x f64], children list
//! ```

use crate::error::HepError;
use crate::varint::Reader;

/// Maximum nesting depth accepted before the graph is rejected.
pub const MAX_DEPTH: usize = 64;
/// Maximum number of nodes accepted across the whole graph.
pub const MAX_NODES: usize = 1 << 22;

/// PDF blend modes, in wire order.
const BLEND_MODES: [&str; 16] = [
    "Normal",
    "Multiply",
    "Screen",
    "Overlay",
    "Darken",
    "Lighten",
    "ColorDodge",
    "ColorBurn",
    "HardLight",
    "SoftLight",
    "Difference",
    "Exclusion",
    "Hue",
    "Saturation",
    "Color",
    "Luminosity",
];

/// Blend mode applied by a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlendMode {
    /// `Normal`
    Normal,
    /// `Multiply`
    Multiply,
    /// `Screen`
    Screen,
    /// `Overlay`
    Overlay,
    /// `Darken`
    Darken,
    /// `Lighten`
    Lighten,
    /// `ColorDodge`
    ColorDodge,
    /// `ColorBurn`
    ColorBurn,
    /// `HardLight`
    HardLight,
    /// `SoftLight`
    SoftLight,
    /// `Difference`
    Difference,
    /// `Exclusion`
    Exclusion,
    /// `Hue`
    Hue,
    /// `Saturation`
    Saturation,
    /// `Color`
    Color,
    /// `Luminosity`
    Luminosity,
}

impl BlendMode {
    fn from_byte(byte: u8) -> Result<Self, HepError> {
        Ok(match byte {
            0 => Self::Normal,
            1 => Self::Multiply,
            2 => Self::Screen,
            3 => Self::Overlay,
            4 => Self::Darken,
            5 => Self::Lighten,
            6 => Self::ColorDodge,
            7 => Self::ColorBurn,
            8 => Self::HardLight,
            9 => Self::SoftLight,
            10 => Self::Difference,
            11 => Self::Exclusion,
            12 => Self::Hue,
            13 => Self::Saturation,
            14 => Self::Color,
            15 => Self::Luminosity,
            other => {
                return Err(HepError::InvalidValue {
                    section: "paint-graph",
                    detail: format!("blend mode {other} is outside 0..=15"),
                });
            }
        })
    }

    /// Wire-order name, useful for CLI output.
    pub fn name(self) -> &'static str {
        BLEND_MODES[self as usize]
    }
}

/// Mask subtype.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskSubtype {
    /// Alpha mask.
    Alpha,
    /// Luminosity mask.
    Luminosity,
}

/// Soft mask attached to a group.
#[derive(Debug, Clone, PartialEq)]
pub struct SoftMask {
    /// Alpha or luminosity.
    pub subtype: MaskSubtype,
    /// Optional transfer function sampled at `f32`.
    pub transfer: Vec<f32>,
    /// Optional backdrop colour.
    pub backdrop: Option<[f64; 3]>,
    /// Mask content.
    pub children: Vec<PaintNode>,
}

/// Bounds in page units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    /// Left edge.
    pub min_x: f64,
    /// Top edge.
    pub min_y: f64,
    /// Right edge.
    pub max_x: f64,
    /// Bottom edge.
    pub max_y: f64,
}

/// One node of the paint graph.
#[derive(Debug, Clone, PartialEq)]
pub enum PaintNode {
    /// Draw one run.
    Draw {
        /// Index into [`super::DrawRuns::runs`].
        run: u32,
        /// Optional-content id, when conditional.
        optional_content: Option<u32>,
    },
    /// A transparency group.
    Group(Group),
    /// A retained (replayable) page fragment; not produced by HEPR 0.2.3.
    Retained {
        /// Retained page index.
        page: u32,
        /// First command in the fragment.
        first_command: u32,
        /// Command count.
        count: u32,
        /// Raster resource index.
        raster: u32,
        /// Optional-content id, when conditional.
        optional_content: Option<u32>,
    },
}

/// Group state plus children.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Group alpha in `0..=1`.
    pub alpha: f64,
    /// Blend mode.
    pub blend: BlendMode,
    /// Isolated group flag.
    pub isolated: bool,
    /// Knockout group flag.
    pub knockout: bool,
    /// `alphaIsShape` when the wire carries it.
    pub alpha_is_shape: Option<bool>,
    /// Optional-content id.
    pub optional_content: Option<u32>,
    /// Group bounds, when present.
    pub bounds: Option<Bounds>,
    /// Soft mask, when present.
    pub soft_mask: Option<SoftMask>,
    /// Child nodes in paint order.
    pub children: Vec<PaintNode>,
}

/// A decoded paint graph.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaintGraph {
    /// Root nodes in paint order.
    pub roots: Vec<PaintNode>,
}

impl PaintGraph {
    /// Decode a `paint-graph.varint` payload.
    pub fn parse(payload: &[u8]) -> Result<Self, HepError> {
        let mut parser = Parser {
            r: Reader::new(payload, "paint-graph"),
            previous_run: 0,
            nodes: 0,
        };
        let roots = parser.list(0)?;
        parser.r.expect_end()?;
        Ok(Self { roots })
    }

    /// Total node count, recursively.
    pub fn node_count(&self) -> usize {
        fn count(nodes: &[PaintNode]) -> usize {
            nodes
                .iter()
                .map(|node| match node {
                    PaintNode::Draw { .. } | PaintNode::Retained { .. } => 1,
                    PaintNode::Group(group) => {
                        1 + count(&group.children)
                            + group.soft_mask.as_ref().map_or(0, |m| count(&m.children))
                    }
                })
                .sum()
        }
        count(&self.roots)
    }

    /// Maximum nesting depth.
    pub fn depth(&self) -> usize {
        fn walk(nodes: &[PaintNode]) -> usize {
            nodes
                .iter()
                .map(|node| match node {
                    PaintNode::Draw { .. } | PaintNode::Retained { .. } => 1,
                    PaintNode::Group(group) => {
                        let mask = group.soft_mask.as_ref().map_or(0, |m| walk(&m.children));
                        1 + walk(&group.children).max(mask)
                    }
                })
                .max()
                .unwrap_or(0)
        }
        walk(&self.roots)
    }
}

struct Parser<'a> {
    r: Reader<'a>,
    previous_run: i64,
    nodes: usize,
}

impl Parser<'_> {
    fn bump(&mut self, count: usize) -> Result<(), HepError> {
        self.nodes += count;
        if self.nodes > MAX_NODES {
            return Err(HepError::InvalidValue {
                section: "paint-graph",
                detail: format!("node count exceeds {MAX_NODES}"),
            });
        }
        Ok(())
    }

    fn list(&mut self, depth: usize) -> Result<Vec<PaintNode>, HepError> {
        if depth > MAX_DEPTH {
            return Err(HepError::InvalidValue {
                section: "paint-graph",
                detail: format!("nesting depth exceeds {MAX_DEPTH}"),
            });
        }
        let count = self.r.varint()? as usize;
        self.bump(count)?;
        let mut nodes = Vec::with_capacity(count.min(4096));
        let mut index = 0;
        while index < count {
            let header = self.r.u8()?;
            let kind = header & 0b11;
            let conditional = header & 0b100 != 0;
            match kind {
                0 => {
                    if header & 0b1111_1000 != 0 {
                        return Err(bad("draw node sets reserved flag bits"));
                    }
                    let optional_content = if conditional {
                        Some(self.r.varint()?)
                    } else {
                        None
                    };
                    let delta = self.r.zigzag()?;
                    self.previous_run += delta;
                    if self.previous_run < 0 || self.previous_run > u32::MAX as i64 {
                        return Err(bad("draw node resolves to a negative or huge run index"));
                    }
                    nodes.push(PaintNode::Draw {
                        run: self.previous_run as u32,
                        optional_content,
                    });
                }
                2 => {
                    if header & 0b1111_1000 != 0 {
                        return Err(bad("retained node sets reserved flag bits"));
                    }
                    let optional_content = if conditional {
                        Some(self.r.varint()?)
                    } else {
                        None
                    };
                    nodes.push(PaintNode::Retained {
                        page: self.r.varint()?,
                        first_command: self.r.varint()?,
                        count: self.r.varint()?,
                        raster: self.r.varint()?,
                        optional_content,
                    });
                }
                1 => {
                    let mut group = self.group_state(header, conditional)?;
                    group.children = self.list(depth + 1)?;
                    nodes.push(PaintNode::Group(group));
                }
                _ => {
                    // Repeated group: expands into `repeatCount` single-draw groups.
                    if header != 3 {
                        return Err(bad("repeated group sets unsupported flag bits"));
                    }
                    let repeat = self.r.varint()? as usize;
                    if repeat < 2 || repeat > count - index {
                        return Err(bad("repeated group count exceeds its logical list"));
                    }
                    self.bump(repeat - 1)?;
                    let group_header = self.r.u8()?;
                    if group_header & 0b11 != 1 || group_header & 0b0100_0000 != 0 {
                        return Err(bad("repeated group requires an unmasked group header"));
                    }
                    let group = self.group_state(group_header, group_header & 0b100 != 0)?;
                    let draw_header = self.r.u8()?;
                    if draw_header & 0b11 != 0 || draw_header & 0b1111_1000 != 0 {
                        return Err(bad("repeated group has an invalid draw header"));
                    }
                    let first = self.previous_run + self.r.zigzag()?;
                    if first < 0 {
                        return Err(bad("repeated group references a negative run"));
                    }
                    self.previous_run = first + repeat as i64 - 1;
                    for offset in 0..repeat {
                        let mut copy = group.clone();
                        copy.children = vec![PaintNode::Draw {
                            run: (first + offset as i64) as u32,
                            optional_content: None,
                        }];
                        nodes.push(PaintNode::Group(copy));
                    }
                    index += repeat - 1;
                }
            }
            index += 1;
        }
        Ok(nodes)
    }

    fn group_state(&mut self, header: u8, _conditional: bool) -> Result<Group, HepError> {
        let blend = BlendMode::from_byte(self.r.u8()?)?;
        let alpha = self.r.f64()?;
        if !(alpha.is_finite() && (0.0..=1.0).contains(&alpha)) {
            return Err(bad("group alpha is outside 0..=1"));
        }
        let alpha_is_shape = if header & 0b1000_0000 != 0 {
            Some(self.r.u8()? != 0)
        } else {
            None
        };
        let optional_content = if header & 0b100 != 0 {
            Some(self.r.varint()?)
        } else {
            None
        };
        let bounds = if header & 0b0010_0000 != 0 {
            Some(Bounds {
                min_x: self.r.f64()?,
                min_y: self.r.f64()?,
                max_x: self.r.f64()?,
                max_y: self.r.f64()?,
            })
        } else {
            None
        };
        let soft_mask = if header & 0b0100_0000 != 0 {
            Some(self.mask()?)
        } else {
            None
        };
        Ok(Group {
            alpha,
            blend,
            isolated: header & 0b1000 != 0,
            knockout: header & 0b0001_0000 != 0,
            alpha_is_shape,
            optional_content,
            bounds,
            soft_mask,
            children: Vec::new(),
        })
    }

    fn mask(&mut self) -> Result<SoftMask, HepError> {
        let flags = self.r.u8()?;
        if flags & 0b1111_1000 != 0 {
            return Err(bad("mask sets reserved flag bits"));
        }
        let subtype = if flags & 1 != 0 {
            MaskSubtype::Luminosity
        } else {
            MaskSubtype::Alpha
        };
        let transfer = if flags & 2 != 0 {
            let length = self.r.varint()? as usize;
            let mut values = Vec::with_capacity(length.min(4096));
            for _ in 0..length {
                values.push(self.r.f32()?);
            }
            values
        } else {
            Vec::new()
        };
        let backdrop = if flags & 4 != 0 {
            Some([self.r.f64()?, self.r.f64()?, self.r.f64()?])
        } else {
            None
        };
        let children = self.list(0)?;
        Ok(SoftMask {
            subtype,
            transfer,
            backdrop,
            children,
        })
    }
}

fn bad(detail: &str) -> HepError {
    HepError::InvalidValue {
        section: "paint-graph",
        detail: detail.to_string(),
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
    fn decodes_draw_and_group() {
        let mut p = Vec::new();
        varint(&mut p, 2); // two roots
        p.push(0); // draw, run 0
        zigzag(&mut p, 0);
        // group: header = group(1) | isolated(8) | alphaIsShape(128)
        p.push(1 | 8 | 128);
        p.push(0); // blend normal
        p.extend_from_slice(&0.5f64.to_le_bytes()); // alpha
        p.push(1); // alphaIsShape
        varint(&mut p, 1); // one child
        p.push(0); // draw
        zigzag(&mut p, 3); // run 3 (previous run was 0)
        let graph = PaintGraph::parse(&p).unwrap();
        assert_eq!(graph.roots.len(), 2);
        match &graph.roots[1] {
            PaintNode::Group(g) => {
                assert_eq!(g.blend, BlendMode::Normal);
                assert!((g.alpha - 0.5).abs() < 1e-9);
                assert!(g.isolated);
                assert_eq!(g.alpha_is_shape, Some(true));
                assert_eq!(g.children.len(), 1);
                match &g.children[0] {
                    PaintNode::Draw { run, .. } => assert_eq!(*run, 3),
                    _ => panic!("expected draw"),
                }
            }
            other => panic!("expected group, got {other:?}"),
        }
        assert_eq!(graph.node_count(), 3);
        assert_eq!(graph.depth(), 2);
    }

    #[test]
    fn decodes_bounds_and_soft_mask() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        // group with bounds(32) and mask(64); isolated off
        p.push(1 | 32 | 64);
        p.push(1); // blend Multiply
        p.extend_from_slice(&1.0f64.to_le_bytes());
        for v in [1.0f64, 2.0, 3.0, 4.0] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        // mask: alpha + transfer of 2 floats
        p.push(0b0000_0011);
        varint(&mut p, 2);
        p.extend_from_slice(&0.0f32.to_le_bytes());
        p.extend_from_slice(&1.0f32.to_le_bytes());
        varint(&mut p, 1); // mask children
        p.push(0);
        zigzag(&mut p, 0);
        varint(&mut p, 0); // group children: none
        let graph = PaintGraph::parse(&p).unwrap();
        let PaintNode::Group(group) = &graph.roots[0] else {
            panic!("group")
        };
        assert_eq!(group.blend, BlendMode::Multiply);
        assert_eq!(
            group.bounds,
            Some(Bounds {
                min_x: 1.0,
                min_y: 2.0,
                max_x: 3.0,
                max_y: 4.0
            })
        );
        let mask = group.soft_mask.as_ref().unwrap();
        assert_eq!(mask.subtype, MaskSubtype::Luminosity);
        assert_eq!(mask.transfer, vec![0.0, 1.0]);
        assert_eq!(mask.children.len(), 1);
    }

    #[test]
    fn expands_repeated_groups() {
        let mut p = Vec::new();
        varint(&mut p, 3); // logical length includes the three expansions
        p.push(3); // repeated
        varint(&mut p, 3); // repeat three runs
        p.push(1); // group header
        p.push(0); // blend normal
        p.extend_from_slice(&1.0f64.to_le_bytes());
        p.push(0); // draw header
        zigzag(&mut p, 5); // first run 5
        let graph = PaintGraph::parse(&p).unwrap();
        assert_eq!(graph.roots.len(), 3);
        let runs: Vec<u32> = graph
            .roots
            .iter()
            .map(|node| match node {
                PaintNode::Group(g) => match &g.children[0] {
                    PaintNode::Draw { run, .. } => *run,
                    _ => panic!("draw"),
                },
                _ => panic!("group"),
            })
            .collect();
        assert_eq!(runs, [5, 6, 7]);
    }

    #[test]
    fn rejects_reserved_draw_bits() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        p.push(0b0000_1000);
        zigzag(&mut p, 0);
        assert!(matches!(
            PaintGraph::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_bad_blend_mode() {
        let mut p = Vec::new();
        varint(&mut p, 1);
        p.push(1);
        p.push(200);
        p.extend_from_slice(&1.0f64.to_le_bytes());
        assert!(matches!(
            PaintGraph::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_deep_nesting() {
        // An empty chain of nested groups deeper than MAX_DEPTH.
        let mut p = Vec::new();
        varint(&mut p, 1);
        for _ in 0..MAX_DEPTH + 2 {
            p.push(1); // group, no optional fields
            p.push(0); // blend
            p.extend_from_slice(&1.0f64.to_le_bytes());
            varint(&mut p, 1); // one child (the next group)
        }
        p.push(0); // innermost: draw
        zigzag(&mut p, 0);
        assert!(matches!(
            PaintGraph::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut p = Vec::new();
        varint(&mut p, 0);
        p.push(0);
        assert!(matches!(
            PaintGraph::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }
}
