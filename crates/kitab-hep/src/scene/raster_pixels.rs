//! Raster layer pixels: decode `raster/layer-N.<ext>` into RGBA8.
//!
//! Storage classes (mirrored from `raster-layers.varint` flags):
//!
//! | class | payload | decode |
//! |---|---|---|
//! | `Rgba` | raw rows | copy |
//! | `Png` / `Webp` | encoded image | `image` crate |
//! | `Binary` / `Mono` | 1-bit packed rows | MSB-first bit unpack |
//! | `Atlas` | cell of a shared texture | not implemented yet |
//! | `Jbig2` / `Jpx` | coded bitmaps | not implemented yet |
//!
//! A layer with `source = Some(n)` reuses layer `n`'s pixels, and `opacity` multiplies
//! into the alpha channel.

use crate::container::HepFile;
use crate::error::HepError;
use crate::scene::raster_layers::{RasterLayers, Storage};

/// Decoded RGBA8 pixels of one layer.
#[derive(Debug, Clone, PartialEq)]
pub struct RasterImage {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Straight (non-premultiplied) RGBA8 rows.
    pub rgba: Vec<u8>,
}

impl RasterLayers {
    /// Decode the pixels of every layer, in layer order.
    ///
    /// Layers that cannot be decoded yet (atlas, JBIG2, JPX) yield `None`, which the
    /// renderer treats as "skip this layer" rather than failing the page.
    pub fn load_pixels(&self, file: &HepFile<'_>) -> Result<Vec<Option<RasterImage>>, HepError> {
        let mut out: Vec<Option<RasterImage>> = Vec::with_capacity(self.layers.len());
        for (index, layer) in self.layers.iter().enumerate() {
            if let Some(source) = layer.source {
                let reused = out.get(source).cloned().flatten();
                out.push(reused);
                continue;
            }
            let decoded = match layer.storage {
                Storage::Rgba => {
                    let bytes = file.read(&format!("raster/layer-{index}.rgba"))?;
                    let expected = layer.width as usize * layer.height as usize * 4;
                    if bytes.len() < expected {
                        return Err(HepError::InvalidValue {
                            section: "raster/layer",
                            detail: format!("layer {index}: {} bytes for {expected}", bytes.len()),
                        });
                    }
                    Some(RasterImage {
                        width: layer.width,
                        height: layer.height,
                        rgba: bytes[..expected].to_vec(),
                    })
                }
                Storage::Png | Storage::Webp => {
                    let bytes = file.read(&format!(
                        "raster/layer-{index}.{}",
                        layer.storage.extension()
                    ))?;
                    decode_with_image_crate(&bytes).ok()
                }
                Storage::Binary | Storage::Mono => {
                    let bytes = file.read(&format!(
                        "raster/layer-{index}.{}",
                        layer.storage.extension()
                    ))?;
                    Some(unpack_1bit(&bytes, layer.width, layer.height))
                }
                // Atlas cells need the atlas texture; JBIG2/JPX need their codecs.
                Storage::Atlas | Storage::Jbig2 | Storage::Jpx => None,
            };
            out.push(decoded);
        }
        Ok(out)
    }
}

fn decode_with_image_crate(bytes: &[u8]) -> Result<RasterImage, String> {
    let image = image::load_from_memory(bytes).map_err(|error| error.to_string())?;
    let rgba = image.to_rgba8();
    Ok(RasterImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    })
}

/// Unpack MSB-first 1-bit rows into opaque black/white RGBA.
///
/// Row stride is `ceil(width / 8)` bytes; a set bit is black.
pub fn unpack_1bit(bytes: &[u8], width: u32, height: u32) -> RasterImage {
    let stride = width.div_ceil(8) as usize;
    let mut rgba = vec![255u8; width as usize * height as usize * 4];
    for row in 0..height as usize {
        for column in 0..width as usize {
            let byte = bytes.get(row * stride + column / 8).copied().unwrap_or(0);
            if byte & (0x80 >> (column % 8)) != 0 {
                let offset = (row * width as usize + column) * 4;
                rgba[offset] = 0;
                rgba[offset + 1] = 0;
                rgba[offset + 2] = 0;
            }
        }
    }
    RasterImage {
        width,
        height,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpacks_msb_first_rows() {
        // 10x2 image: first row starts with two black pixels, second row with one.
        let bytes = [0b1100_0000, 0b0000_0000, 0b1000_0000, 0b0000_0000];
        let image = unpack_1bit(&bytes, 10, 2);
        assert_eq!(image.width, 10);
        assert_eq!(image.height, 2);
        let pixel = |index: usize| {
            let offset = index * 4;
            [
                image.rgba[offset],
                image.rgba[offset + 1],
                image.rgba[offset + 2],
                image.rgba[offset + 3],
            ]
        };
        assert_eq!(pixel(0), [0, 0, 0, 255]);
        assert_eq!(pixel(1), [0, 0, 0, 255]);
        assert_eq!(pixel(2), [255, 255, 255, 255]);
        assert_eq!(pixel(10), [0, 0, 0, 255], "second row, first pixel");
        assert_eq!(pixel(11), [255, 255, 255, 255]);
    }
}
