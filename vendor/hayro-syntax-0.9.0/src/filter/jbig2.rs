use crate::bit_reader::BitWriter;
use crate::object::Dict;
use crate::object::Stream;
use crate::object::dict::keys::JBIG2_GLOBALS;
use crate::object::stream::{FilterResult, ImageColorSpace, ImageData, ImageDecodeParams};
use alloc::borrow::Cow;
use alloc::vec;
use alloc::vec::Vec;

fn legacy_output() -> bool {
    #[cfg(feature = "std")]
    {
        static LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *LEGACY.get_or_init(|| std::env::var("KITAB_PDF_JBIG2_LEGACY").is_ok_and(|v| v == "1"))
    }
    #[cfg(not(feature = "std"))]
    { false }
}

#[path = "jbig2_output.rs"]
mod output;
use output::expand_row;

#[cfg(feature = "std")]
#[path = "jbig2_globals_cache.rs"]
mod globals_cache;

/// Decode JBIG2 data from a PDF stream.
///
/// The `params` dictionary may contain a `JBIG2Globals` entry pointing to
/// a stream with shared symbol dictionaries.
pub(crate) fn decode(
    data: &[u8],
    params: &Dict<'_>,
    image_params: &ImageDecodeParams,
) -> Option<FilterResult<'static>> {
    let globals = params
        .get::<Stream<'_>>(JBIG2_GLOBALS)
        .and_then(|g| g.decoded_data().ok());

    let settings = hayro_jbig2::DecodeSettings { strict: false };
    // The decoded dictionaries are reusable: a book usually attaches one globals
    // stream to a run of pages, so parsing it per image repeats identical work.
    #[cfg(feature = "std")]
    let globals = match globals.as_deref() {
        Some(bytes) => Some(globals_cache::decoded_globals(bytes)?),
        None => None,
    };
    #[cfg(not(feature = "std"))]
    let globals = globals
        .as_deref()
        .map(|bytes| hayro_jbig2::Globals::new(bytes, &settings))
        .transpose()
        .ok()?
        .map(alloc::sync::Arc::new);
    let page = hayro_jbig2::Page::new_embedded(data, globals.as_deref(), &settings).ok()?;

    // Whenever possible (if we don't have an indexed color space), we convert
    // the data as 8-bit instead of 1-bit, so that it can be easier converted
    // into an RGBA8 image.

    // We need to invert the color because JBIG2 uses black = 1 and
    // white = 0, but PDF uses the opposite.
    let (decoded, bpc) = if image_params.is_indexed {
        let row_bytes = (page.width() as usize).div_ceil(8);
        let mut packed = vec![0_u8; row_bytes * page.height() as usize];

        struct BitWriterDecoder<'a> {
            writer: BitWriter<'a>,
        }

        impl hayro_jbig2::Decoder for BitWriterDecoder<'_> {
            fn push_pixel(&mut self, black: bool) {
                let _ = self.writer.write(u32::from(!black));
            }

            fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
                let byte_value = if black { 0x00 } else { 0xFF };
                let _ = self.writer.fill_bytes(byte_value, chunk_count as usize);
            }

            fn next_line(&mut self) {
                // Images need to be padded to the byte boundary after each row.
                self.writer.align();
            }
        }

        let writer = BitWriter::new(&mut packed, 1)?;
        let mut decoder = BitWriterDecoder { writer };
        page.decode(&mut decoder).ok()?;

        (packed, 1)
    } else {
        struct Luma8Decoder {
            output: Vec<u8>,
            pos: usize,
        }

        impl hayro_jbig2::Decoder for Luma8Decoder {
            fn push_pixel(&mut self, black: bool) {
                if black {
                    self.output[self.pos] = 0x00;
                }

                self.pos += 1;
            }

            fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
                let count = chunk_count as usize * 8;

                if black {
                    self.output[self.pos..self.pos + count].fill(0x00);
                }

                self.pos += count;
            }

            fn next_line(&mut self) {}

            fn push_packed_row(&mut self, words: &[u32], width: u32) -> bool {
                if legacy_output() {
                    return false;
                }
                expand_row(words, &mut self.output[self.pos..self.pos + width as usize]);
                self.pos += width as usize;
                true
            }
        }

        let mut decoder = Luma8Decoder {
            output: vec![0xFF; page.width() as usize * page.height() as usize],
            pos: 0,
        };
        page.decode(&mut decoder).ok()?;

        (decoder.output, 8)
    };

    Some(FilterResult {
        data: Cow::Owned(decoded),
        image_data: Some(ImageData {
            alpha: None,
            color_space: Some(ImageColorSpace::Gray),
            bits_per_component: bpc,
            width: page.width(),
            height: page.height(),
        }),
    })
}
