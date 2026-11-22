//! `geometry/raster-layers.varint`: raster image layers (atlas cells, shared
//! sections, raw JPX).
//!
//! Verified against HEPR's own reader (`dist/bundler/hepRasterLayers.js`), which is
//! stricter than the prose spec: storage occupies the low **three** bits and there
//! are four "extended storage" flags that must not carry a base storage value.
//!
//! ```text
//! atlasCount: varint
//! per atlas:  encoding u8 (0 = rgba, 1 = png), width varint, height varint
//! layerCount: varint
//! per layer:  flags u8   bits 0-2 storage: 0 rgba, 1 png, 2 webp, 3 atlas,
//!                        4 mono, 5 jbig2, 6 binary, 7 jpx
//!                        bit 3 monochrome, bit 4 jbig2, bit 5 binary, bit 6 shared
//!                        (v15), bit 7 jpx (v16); bit 2 is opacity
//!             width varint, height varint
//!             paintOrder zigzag delta, pageIndex zigzag delta
//!             shared back-distance varint      (bit 6 only)
//!             atlas index + x/y zigzag         (storage atlas only)
//!             opacity f64                      (bit 2 only)
//! matrix:     layerCount * 24 bytes: xor-delta + byte-shuffled float32,
//!             laid out component-major (six arrays of layerCount values)
//! ```
//!
//! The matrix layout is `component * layerCount + index`, so layer `i`'s `a` value is
//! float `0 * layerCount + i`. Decoding unshuffles by byte lane first, then undoes the
//! XOR delta chain across the whole float array.

use crate::error::HepError;
use crate::varint::Reader;

const FLAG_STORAGE_MASK: u8 = 0b0000_0011;
const FLAG_OPACITY: u8 = 0b0000_0100;
const FLAG_MONOCHROME: u8 = 0b0000_1000;
const FLAG_JBIG2: u8 = 0b0001_0000;
const FLAG_BINARY: u8 = 0b0010_0000;
const FLAG_SHARED: u8 = 0b0100_0000;
const FLAG_JPX: u8 = 0b1000_0000;
const EXTENDED_FLAGS: u8 = FLAG_MONOCHROME | FLAG_JBIG2 | FLAG_BINARY | FLAG_JPX;

/// How a layer's pixels are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Raw RGBA8 rows.
    Rgba,
    /// PNG image.
    Png,
    /// WebP image.
    Webp,
    /// Cell inside a shared atlas texture.
    Atlas,
    /// 1-bit monochrome bitmap.
    Mono,
    /// JBIG2-coded bitmap.
    Jbig2,
    /// Opaque binary blob (writer-defined packing).
    Binary,
    /// Raw JPEG 2000 codestream.
    Jpx,
}

impl Storage {
    fn from_bits(flags: u8) -> Result<Self, HepError> {
        let extended = flags & EXTENDED_FLAGS;
        let base = flags & FLAG_STORAGE_MASK;
        // Extended storage bits may appear alone; combining them with a base storage
        // value (or with each other) is a contradiction the writer never produces.
        let conflicting = extended != 0 && (base != 0 || !extended.is_power_of_two());
        if conflicting {
            return Err(HepError::InvalidValue {
                section: "raster-layers",
                detail: format!("conflicting storage flags in {flags:#04x}"),
            });
        }
        Ok(if flags & FLAG_JPX != 0 {
            Storage::Jpx
        } else if flags & FLAG_BINARY != 0 {
            Storage::Binary
        } else if flags & FLAG_JBIG2 != 0 {
            Storage::Jbig2
        } else if flags & FLAG_MONOCHROME != 0 {
            Storage::Mono
        } else {
            match base {
                0 => Storage::Rgba,
                1 => Storage::Png,
                2 => Storage::Webp,
                3 => Storage::Atlas,
                _ => Storage::Rgba,
            }
        })
    }

    /// File extension used by the standalone pixel section (`raster/layer-N.<ext>`).
    pub fn extension(self) -> &'static str {
        match self {
            Self::Rgba => "rgba",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Atlas => "atlas",
            Self::Mono => "mono",
            Self::Jbig2 => "jbig2",
            Self::Binary => "binary",
            Self::Jpx => "jpx",
        }
    }
}

/// Atlas texture descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Atlas {
    /// 0 = rgba, 1 = png.
    pub encoding: u8,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// One raster layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RasterLayer {
    /// Pixel storage.
    pub storage: Storage,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Paint order (absolute, after accumulating the delta).
    pub paint_order: u32,
    /// Page index this layer belongs to.
    pub page_index: u32,
    /// Optional layer opacity in `0..=1`.
    pub opacity: Option<f64>,
    /// Index of an earlier layer whose pixel section this layer reuses.
    pub source: Option<usize>,
    /// Atlas cell location, when [`Storage::Atlas`].
    pub cell: Option<(u32, i32, i32)>,
    /// `[a, b, c, d, e, f]` affine coefficients.
    pub matrix: [f32; 6],
}

/// All raster layers of a document.
#[derive(Debug, Clone, Default)]
pub struct RasterLayers {
    /// Atlas textures.
    pub atlases: Vec<Atlas>,
    /// Layers in paint order.
    pub layers: Vec<RasterLayer>,
}

impl RasterLayers {
    /// Decode a `raster-layers.varint` payload.
    pub fn parse(payload: &[u8]) -> Result<Self, HepError> {
        let mut r = Reader::new(payload, "raster-layers");
        let atlas_count = r.varint()? as usize;
        let mut atlases = Vec::with_capacity(atlas_count.min(64));
        for index in 0..atlas_count {
            let encoding = r.u8()?;
            if encoding > 1 {
                return Err(HepError::InvalidValue {
                    section: "raster-layers",
                    detail: format!("atlas {index} encoding {encoding} is outside 0..=1"),
                });
            }
            let width = r.varint()?;
            let height = r.varint()?;
            if width == 0 || height == 0 {
                return Err(HepError::InvalidValue {
                    section: "raster-layers",
                    detail: format!("atlas {index} is {width}x{height}"),
                });
            }
            atlases.push(Atlas {
                encoding,
                width,
                height,
            });
        }

        let layer_count = r.varint()? as usize;
        let mut layers = Vec::with_capacity(layer_count.min(1 << 20));
        let mut paint_order: i64 = 0;
        let mut page_index: i64 = 0;
        let mut previous_cell: Option<(u32, i32, i32)> = None; // (atlas, right, y)
        for index in 0..layer_count {
            // Every bit of the flag byte is meaningful (2 storage bits, opacity, four
            // extended storage bits, shared), so there is no reserved-bit check here.
            let flags = r.u8()?;
            let storage = Storage::from_bits(flags)?;
            let width = r.varint()?;
            let height = r.varint()?;
            if width == 0 || height == 0 {
                return Err(HepError::InvalidValue {
                    section: "raster-layers",
                    detail: format!("layer {index} is {width}x{height}"),
                });
            }
            paint_order += r.zigzag()?;
            page_index += r.zigzag()?;
            if paint_order < 0 || page_index < 0 {
                return Err(HepError::InvalidValue {
                    section: "raster-layers",
                    detail: format!("layer {index} resolves to negative paintOrder/pageIndex"),
                });
            }
            let source = if flags & FLAG_SHARED != 0 {
                let distance = r.varint()? as usize;
                if distance == 0 || distance > index {
                    return Err(HepError::InvalidValue {
                        section: "raster-layers",
                        detail: format!("layer {index} shares {distance} layers back"),
                    });
                }
                Some(index - distance)
            } else {
                None
            };
            let cell = if storage == Storage::Atlas {
                let atlas = r.varint()?;
                if atlas as usize >= atlases.len() {
                    return Err(HepError::InvalidValue {
                        section: "raster-layers",
                        detail: format!(
                            "layer {index} references atlas {atlas} of {}",
                            atlases.len()
                        ),
                    });
                }
                let same_atlas = previous_cell.is_some_and(|(a, _, _)| a == atlas);
                let (base_x, base_y) = previous_cell
                    .filter(|(a, _, _)| *a == atlas)
                    .map(|(_, right, y)| (right, y))
                    .unwrap_or((0, 0));
                let x = r.zigzag()? as i32 + if same_atlas { base_x } else { 0 };
                let y = r.zigzag()? as i32 + if same_atlas { base_y } else { 0 };
                let atlas_desc = atlases[atlas as usize];
                if x < 0
                    || y < 0
                    || x as u32 + width > atlas_desc.width
                    || y as u32 + height > atlas_desc.height
                {
                    return Err(HepError::InvalidValue {
                        section: "raster-layers",
                        detail: format!(
                            "layer {index} cell ({x},{y}) {width}x{height} does not fit atlas {atlas} {}x{}",
                            atlas_desc.width, atlas_desc.height
                        ),
                    });
                }
                previous_cell = Some((atlas, x + width as i32, y));
                Some((atlas, x, y))
            } else {
                None
            };
            let opacity = if flags & FLAG_OPACITY != 0 {
                let value = r.f64()?;
                if !(value.is_finite() && (0.0..=1.0).contains(&value)) {
                    return Err(HepError::InvalidValue {
                        section: "raster-layers",
                        detail: format!("layer {index} opacity {value}"),
                    });
                }
                Some(value)
            } else {
                None
            };
            layers.push(RasterLayer {
                storage,
                width,
                height,
                paint_order: paint_order as u32,
                page_index: page_index as u32,
                opacity,
                source,
                cell,
                matrix: [0.0; 6],
            });
        }

        let matrix_bytes = r.bytes(24 * layer_count)?;
        r.expect_end()?;
        decode_matrices(matrix_bytes, layer_count, &mut layers)?;
        Ok(Self { atlases, layers })
    }
}

/// Decode the xor-delta, byte-shuffled float32 matrix block.
///
/// Wire order: all 4-byte words' lane 0 bytes first, then lane 1..3 (byte shuffle).
/// Logical order: six component arrays of `layer_count` values each.
fn decode_matrices(
    bytes: &[u8],
    layer_count: usize,
    layers: &mut [RasterLayer],
) -> Result<(), HepError> {
    let float_count = layer_count * 6;
    let expected = float_count * 4;
    if bytes.len() != expected {
        return Err(HepError::InvalidValue {
            section: "raster-layers",
            detail: format!("matrix block is {} bytes, expected {expected}", bytes.len()),
        });
    }
    let mut words = vec![0u32; float_count];
    let mut previous = 0u32;
    for index in 0..float_count {
        let mut word = 0u32;
        for lane in 0..4 {
            let byte = bytes[lane * float_count + index];
            word |= u32::from(byte) << (8 * lane as u32);
        }
        let value = word ^ previous;
        previous = value;
        words[index] = value;
    }
    for (index, layer) in layers.iter_mut().enumerate() {
        for component in 0..6 {
            let value = f32::from_bits(words[component * layer_count + index]);
            if !value.is_finite() {
                return Err(HepError::InvalidValue {
                    section: "raster-layers",
                    detail: format!("layer {index} matrix component {component} is not finite"),
                });
            }
            layer.matrix[component] = value;
        }
    }
    Ok(())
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

    /// Mirror of `encodeXorDeltaByteShuffledFloat32`.
    fn encode_matrices(values: &[f32]) -> Vec<u8> {
        let words: Vec<u32> = values.iter().map(|v| v.to_bits()).collect();
        let mut deltas = Vec::with_capacity(words.len());
        let mut previous = 0u32;
        for word in &words {
            deltas.push(word ^ previous);
            previous = *word;
        }
        let mut bytes = vec![0u8; deltas.len() * 4];
        for (i, word) in deltas.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        let mut shuffled = vec![0u8; bytes.len()];
        let count = deltas.len();
        for lane in 0..4 {
            for i in 0..count {
                shuffled[lane * count + i] = bytes[i * 4 + lane];
            }
        }
        shuffled
    }

    #[test]
    fn decodes_webp_and_binary_layers_with_matrices() {
        let mut p = Vec::new();
        varint(&mut p, 0); // no atlases
        varint(&mut p, 2); // two layers
        // layer 0: webp 100x50, page 0
        p.push(0b0000_0010);
        varint(&mut p, 100);
        varint(&mut p, 50);
        zigzag(&mut p, 0);
        zigzag(&mut p, 0);
        // layer 1: rgba + binary flag, 10x10, page 1
        p.push(0b0010_0000);
        varint(&mut p, 10);
        varint(&mut p, 10);
        zigzag(&mut p, 1);
        zigzag(&mut p, 1);
        // component-major: a=1,1 b=0,0 c=0,0 d=1,1 e=10,20 f=5,5
        let mut values = Vec::new();
        for component in [
            [1.0, 1.0],
            [0.0, 0.0],
            [0.0, 0.0],
            [1.0, 1.0],
            [10.0, 20.0],
            [5.0, 5.0],
        ] {
            values.extend_from_slice(&component);
        }
        p.extend_from_slice(&encode_matrices(&values));
        let layers = RasterLayers::parse(&p).unwrap();
        assert_eq!(layers.layers.len(), 2);
        assert_eq!(layers.layers[0].storage, Storage::Webp);
        assert_eq!(layers.layers[1].storage, Storage::Binary);
        assert_eq!(layers.layers[1].paint_order, 1);
        assert_eq!(layers.layers[1].page_index, 1);
        assert_eq!(layers.layers[0].matrix, [1.0, 0.0, 0.0, 1.0, 10.0, 5.0]);
        assert_eq!(layers.layers[1].matrix, [1.0, 0.0, 0.0, 1.0, 20.0, 5.0]);
    }

    #[test]
    fn decodes_atlas_cell_deltas() {
        let mut p = Vec::new();
        varint(&mut p, 1); // one atlas
        p.push(1); // png
        varint(&mut p, 64);
        varint(&mut p, 64);
        varint(&mut p, 2);
        for (index, (x, y)) in [(0i64, 0i64), (16, 0)].into_iter().enumerate() {
            p.push(0b0000_0011); // atlas
            varint(&mut p, 16);
            varint(&mut p, 16);
            zigzag(&mut p, index as i64);
            zigzag(&mut p, 0);
            varint(&mut p, 0); // atlas 0
            if index == 0 {
                zigzag(&mut p, x);
                zigzag(&mut p, y);
            } else {
                // x is stored relative to the previous cell's right edge (16)
                zigzag(&mut p, x - 16);
                zigzag(&mut p, y);
            }
        }
        let mut values = vec![0.0f32; 12];
        values[0] = 1.0; // a of layer 0
        values[1] = 1.0; // a of layer 1
        p.extend_from_slice(&encode_matrices(&values));
        let layers = RasterLayers::parse(&p).unwrap();
        assert_eq!(layers.layers[0].cell, Some((0, 0, 0)));
        assert_eq!(layers.layers[1].cell, Some((0, 16, 0)));
    }

    #[test]
    fn rejects_conflicting_storage_flags() {
        let mut p = Vec::new();
        varint(&mut p, 0);
        varint(&mut p, 1);
        p.push(0b0000_1010); // mono + base storage 2 -> conflict
        varint(&mut p, 1);
        varint(&mut p, 1);
        zigzag(&mut p, 0);
        zigzag(&mut p, 0);
        p.extend_from_slice(&[0u8; 24]);
        assert!(matches!(
            RasterLayers::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_out_of_range_atlas() {
        let mut p = Vec::new();
        varint(&mut p, 0);
        varint(&mut p, 1);
        p.push(0b0000_0011);
        varint(&mut p, 10);
        varint(&mut p, 10);
        zigzag(&mut p, 0);
        zigzag(&mut p, 0);
        varint(&mut p, 7); // atlas 7 does not exist
        zigzag(&mut p, 0);
        zigzag(&mut p, 0);
        p.extend_from_slice(&[0u8; 24]);
        assert!(matches!(
            RasterLayers::parse(&p),
            Err(HepError::InvalidValue { .. })
        ));
    }

    #[test]
    fn rejects_truncated_matrix_block() {
        let mut p = Vec::new();
        varint(&mut p, 0);
        varint(&mut p, 1);
        p.push(0);
        varint(&mut p, 1);
        varint(&mut p, 1);
        zigzag(&mut p, 0);
        zigzag(&mut p, 0);
        assert!(matches!(
            RasterLayers::parse(&p),
            Err(HepError::TruncatedSection { .. })
        ));
    }
}
