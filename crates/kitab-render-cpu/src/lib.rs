//! CPU rasterization for native PDF page scenes.
//!
//! The `hep` feature additionally exposes the research archive renderer and its
//! render-plan API. Product builds leave it disabled; research tools opt in.

pub mod image_cache;
pub mod native;
pub mod pixels;

#[cfg(feature = "hep")]
pub mod plan;

#[cfg(feature = "hep")]
mod hep;
#[cfg(feature = "hep")]
pub use hep::*;

use vello_cpu::Pixmap;

/// Encode a pixmap as PNG.
pub fn to_png(pixmap: Pixmap) -> Result<Vec<u8>, String> {
    pixmap.into_png().map_err(|error| error.to_string())
}
