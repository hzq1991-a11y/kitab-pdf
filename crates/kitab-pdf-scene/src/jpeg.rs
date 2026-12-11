//! Optional Windows fast path for embedded JPEG images.
//!
//! Scanned books put one 4400x6100 JPEG on every page. Decoding it at sensor resolution costs
//! ~30 ms per page and produces a 108 MB RGBA buffer, even though the page only ever shows it
//! at a fraction of that. The Windows Imaging Component decoder used here can produce a
//! DCT-scaled decode (1/2, 1/4, 1/8) in the same pass, so a half-size decode costs ~12 ms and
//! 27 MB instead of ~30 ms and 108 MB.
//!
//! The fast path is deliberately narrow: only a single `DCTDecode` stream whose dictionary says
//! `DeviceRGB`/`DeviceGray`, with no mask, `/Decode` array or `/DecodeParms`, and no embedded ICC
//! profile (WIC would colour-manage it, hayro does not). Anything else keeps using hayro's
//! decoder, which owns the full compatibility story. `KITAB_PDF_JPEG_SCALE=0` disables the fast
//! path, `1` keeps full resolution, and `2|4|8` force a decode factor.
//!
//! Within that gate the decoder is whichever is available and fastest: TurboJPEG when its DLL is
//! installed (see [`crate::jpeg_turbo`]; it scales and writes straight RGBA, so no channel swap),
//! then WIC for a scaled decode, then hayro at source resolution.
//!
//! The scene scales the image matrix by `encoded size / decoded size`, so a scaled decode covers
//! exactly the same page rectangle. Deep zoom therefore shows a softer image than a full decode;
//! the default target keeps twice the page's own resolution (native at 200% zoom). On a 4412x6126
//! scan that is a 1/2 decode: 40.5 dB PSNR against the full decode, ~12 ms instead of ~30 ms and
//! 27 MB instead of 108 MB of RGBA.

use hayro::hayro_syntax::Filter;
use hayro::hayro_syntax::object::Name;
use hayro::hayro_syntax::object::stream::Stream;

/// A JPEG decoded at a reduced resolution, as tightly packed rows.
pub(crate) struct ScaledJpeg {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
}

/// Channel order of a decoded [`ScaledJpeg`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PixelFormat {
    /// Windows Imaging Component output; needs the in-place BGRA to RGBA swap.
    Bgra,
    /// TurboJPEG output; already straight RGBA8.
    Rgba,
}

/// Floor under the compile detail when scaling scanned JPEGs (`KITAB_PDF_JPEG_DETAIL_MIN`).
///
/// The default remains `2.0`: although a `1.0` floor reduces decoded bytes,
/// native-resolution DCT decoding visibly softens fine text after bilinear
/// sampling. The override allows measuring that quality/performance tradeoff.
pub(crate) fn detail_floor() -> f32 {
    static FLOOR: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| {
        std::env::var("KITAB_PDF_JPEG_DETAIL_MIN")
            .ok()
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(crate::device::DEFAULT_DETAIL)
    })
}

/// Decode `stream` at a resolution scaled to the page, or `None` to let hayro decode it.
///
/// `detail` is the resolution the caller needs relative to the page's own pixels: `2.0` keeps
/// twice the page resolution (native at 200% zoom), `4.0` keeps four times (native at 400%).
/// At `1.0` the image is not oversampled and hayro decodes it in full.
pub(crate) fn decode_scaled(
    stream: &Stream<'_>,
    width: u32,
    height: u32,
    matrix: &[f32; 6],
    detail: f32,
) -> Option<ScaledJpeg> {
    let setting = std::env::var("KITAB_PDF_JPEG_SCALE").ok();
    if setting.as_deref() == Some("0") || width == 0 || height == 0 || !plain_jpeg(stream) {
        return None;
    }

    let divisor = if detail == f32::INFINITY {
        // Infinite detail is the explicit source-resolution mode. It takes precedence over the
        // diagnostic environment override as well as automatic DCT scaling; only a decoder that
        // can deliver exactly those pixels (TurboJPEG, checked below) may take it.
        1
    } else {
        match setting
            .as_deref()
            .and_then(|value| value.parse::<u32>().ok())
        {
            // Source resolution: TurboJPEG when it is installed, else hayro (colour-identical and
            // faster than a full WIC decode).
            Some(1) => 1,
            Some(forced) if forced >= 2 => forced.min(8),
            _ => {
                let page_width =
                    (matrix[0] * matrix[0] + matrix[1] * matrix[1]).sqrt() * width as f32;
                let page_height =
                    (matrix[2] * matrix[2] + matrix[3] * matrix[3]).sqrt() * height as f32;
                // `None` means the image is not oversampled: decode it in full.
                automatic_divisor(width, height, page_width, page_height, detail).unwrap_or(1)
            }
        }
    };

    let encoded = stream.raw_data();
    // WIC applies an embedded ICC profile while hayro decodes without colour management;
    // keeping such images on hayro avoids a colour shift nobody asked for.
    if encoded
        .windows(b"ICC_PROFILE".len())
        .any(|window| window == b"ICC_PROFILE")
    {
        return None;
    }
    if let Some((pixels, decoded_width, decoded_height)) = turbo_decode(
        &encoded,
        divisor,
        (width.div_ceil(divisor), height.div_ceil(divisor)),
    ) {
        return Some(ScaledJpeg {
            pixels,
            width: decoded_width,
            height: decoded_height,
            format: PixelFormat::Rgba,
        });
    }
    if divisor == 1 {
        return None;
    }
    let (pixels, decoded_width, decoded_height) = wic_decode(&encoded, divisor)?;
    Some(ScaledJpeg {
        pixels,
        width: decoded_width,
        height: decoded_height,
        format: PixelFormat::Bgra,
    })
}

/// Largest power-of-two decode factor that still leaves `detail` times the page's resolution.
///
/// A 4412 px wide scan laid over 1103 pt at `detail = 2.0` keeps `ceil(2 * 1103) = 2206` px,
/// i.e. a factor of two; at `detail = 4.0` it keeps the full 4412 px and hayro decodes the image
/// itself. Images that are not oversampled return `None`.
fn automatic_divisor(
    width: u32,
    height: u32,
    page_width: f32,
    page_height: f32,
    detail: f32,
) -> Option<u32> {
    let detail = detail.max(0.0);
    let target_width = (page_width * detail).max(1.0);
    let target_height = (page_height * detail).max(1.0);
    let ratio = (width as f32 / target_width).min(height as f32 / target_height);
    let mut divisor = 1u32;
    while divisor < 8 && (divisor * 2) as f32 <= ratio {
        divisor *= 2;
    }
    (divisor > 1).then_some(divisor)
}

/// Whether WIC reproduces this stream exactly: one JPEG filter, plain 8-bit RGB or gray pixels.
fn plain_jpeg(stream: &Stream<'_>) -> bool {
    let filters = stream.filters();
    if filters.len() != 1 || filters[0] != Filter::DctDecode {
        return false;
    }

    let dict = stream.dict();
    for key in [
        b"Mask".as_slice(),
        b"SMask",
        b"SMaskInData",
        b"Decode",
        b"DecodeParms",
    ] {
        if dict.contains_key(key) {
            return false;
        }
    }

    let colorspace: Option<Name<'_>> = dict.get(b"ColorSpace");
    match colorspace {
        Some(name) => {
            let name: &[u8] = name.as_ref();
            name == b"DeviceRGB" || name == b"DeviceGray"
        }
        None => false,
    }
}

#[cfg(windows)]
fn turbo_decode(encoded: &[u8], divisor: u32, expected: (u32, u32)) -> Option<(Vec<u8>, u32, u32)> {
    let decoded = crate::jpeg_turbo::decode(encoded, divisor, expected)?;
    Some((decoded.pixels, decoded.width, decoded.height))
}

#[cfg(not(windows))]
fn turbo_decode(
    _encoded: &[u8],
    _divisor: u32,
    _expected: (u32, u32),
) -> Option<(Vec<u8>, u32, u32)> {
    None
}

#[cfg(windows)]
fn wic_decode(encoded: &[u8], divisor: u32) -> Option<(Vec<u8>, u32, u32)> {
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSourceTransform,
        IWICImagingFactory, WICBitmapTransformRotate0, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::core::Interface;

    // SAFETY: every call below is a synchronous WIC/COM call. The encoded bytes outlive the
    // stream and decoder that borrow them, and the destination buffer is sized from the
    // dimensions WIC itself reports.
    unsafe {
        // WIC is apartment-neutral; any thread that compiles a page can use it.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = factory.CreateStream().ok()?;
        stream.InitializeFromMemory(encoded).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let transform: IWICBitmapSourceTransform = frame.cast().ok()?;

        let (mut source_width, mut source_height) = (0u32, 0u32);
        frame.GetSize(&mut source_width, &mut source_height).ok()?;

        let divisor = divisor.max(1);
        let mut width = (source_width / divisor).max(1);
        let mut height = (source_height / divisor).max(1);
        transform.GetClosestSize(&mut width, &mut height).ok()?;

        if u64::from(width) * u64::from(height) > 100_000_000 {
            return None;
        }
        let stride = width.checked_mul(4)?;
        let length = usize::try_from(stride).ok()?.checked_mul(height as usize)?;
        let mut pixels = vec![0u8; length];
        transform
            .CopyPixels(
                std::ptr::null(),
                width,
                height,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapTransformRotate0,
                stride,
                &mut pixels,
            )
            .ok()?;
        Some((pixels, width, height))
    }
}

#[cfg(not(windows))]
fn wic_decode(_encoded: &[u8], _divisor: u32) -> Option<(Vec<u8>, u32, u32)> {
    None
}
