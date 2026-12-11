//! Diagnostic census of raster-image decodes during scene compilation (E3).
//!
//! Every [`crate::Item::Image`] is produced by a decode: either the scaled JPEG path or
//! hayro's full decode. Nothing caches those pixels across draws, pages or compilations,
//! so the only way to tell whether that work is being repeated is to count it where it
//! happens. This module is that counter.
//!
//! It is off unless `KITAB_PDF_IMAGE_CENSUS=1` (or [`enable`] is called), in which case
//! each decode appends a [`ImageDecode`] to a process-wide list that [`take`] drains.
//! Records are attributed to whatever the caller was compiling, so a probe must leave the
//! list empty when it starts a page and drain it before starting the next one — the census
//! is a diagnostic, not a per-page ledger the library maintains.
//!
//! The record also carries the source stream's filter chain (E1), so a probe can attribute
//! decode and conversion time to a codec (DCT, JPX, JBIG2, CCITT, Flate…) instead of
//! lumping every image filter together.

use std::{
    env,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// One raster-image decode: which object, at what size, taking how long.
#[derive(Debug, Clone)]
pub struct ImageDecode {
    /// Identity of the source stream (`CacheKey` of the image XObject's stream).
    pub key: u128,
    /// Decoded pixel width.
    pub width: u32,
    /// Decoded pixel height.
    pub height: u32,
    /// Wall time inside the decoder.
    pub duration: Duration,
    /// Scaled-JPEG fast path only: WIC and eligibility work before conversion.
    pub jpeg_decode: Duration,
    /// Scaled-JPEG fast path only: BGRA to straight RGBA conversion.
    pub jpeg_convert: Duration,
    /// Decoded source pixel format for the general hayro path.
    pub format: &'static str,
    /// Source stream filter chain, e.g. `[FlateDecode]`, `[DctDecode]` or `[FlateDecode+DctDecode]`.
    ///
    /// Empty when the stream declares no filter. Covers the decoded image object, not a
    /// soft mask or stencil that was decoded alongside it. The scaled-JPEG fast path labels
    /// itself `DCT(WIC)` so it can be told apart from a DCT stream hayro had to decode.
    pub filters: String,
    /// Time spent expanding the decoded source into the scene RGBA payload.
    pub convert: Duration,
}

impl ImageDecode {
    /// Bytes the straight-RGBA payload occupies in the scene.
    pub fn bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static FROM_ENV: OnceLock<bool> = OnceLock::new();
static DECODES: Mutex<Vec<ImageDecode>> = Mutex::new(Vec::new());

/// Whether decodes are currently being recorded.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
        || *FROM_ENV.get_or_init(|| {
            env::var("KITAB_PDF_IMAGE_CENSUS").is_ok_and(|value| !value.is_empty() && value != "0")
        })
}

/// Turns the census on for this process regardless of the environment.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// Drains and returns the decodes recorded since the last call.
pub fn take() -> Vec<ImageDecode> {
    DECODES
        .lock()
        .map(|mut decodes| std::mem::take(&mut *decodes))
        .unwrap_or_default()
}

/// Discards anything recorded so far.
pub fn reset() {
    if let Ok(mut decodes) = DECODES.lock() {
        decodes.clear();
    }
}

/// Brackets one decode: `let census = census::start(key); …; census.finish(w, h);`
pub(crate) struct DecodeTimer {
    key: u128,
    started: Instant,
}

/// Starts timing one decode of `key`, or returns `None` when the census is off.
pub(crate) fn start(key: u128) -> Option<DecodeTimer> {
    enabled().then(|| DecodeTimer {
        key,
        started: Instant::now(),
    })
}

impl DecodeTimer {
    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub(crate) fn finish_jpeg(
        self,
        width: u32,
        height: u32,
        decoded: Duration,
        converted: Duration,
    ) {
        if let Ok(mut rows) = DECODES.lock() {
            rows.push(ImageDecode {
                key: self.key,
                width,
                height,
                duration: self.started.elapsed(),
                jpeg_decode: decoded,
                jpeg_convert: converted.saturating_sub(decoded),
                format: "jpeg-bgra",
                filters: "DCT(WIC)".to_owned(),
                convert: converted.saturating_sub(decoded),
            });
        }
    }

    /// Records the decode with its dimensions, filter chain and conversion segment.
    pub(crate) fn finish(
        self,
        width: u32,
        height: u32,
        format: &'static str,
        filters: String,
        convert: Duration,
    ) {
        if let Ok(mut rows) = DECODES.lock() {
            rows.push(ImageDecode {
                key: self.key,
                width,
                height,
                duration: self.started.elapsed(),
                jpeg_decode: Duration::ZERO,
                jpeg_convert: Duration::ZERO,
                format,
                filters,
                convert,
            });
        }
    }
}

/// Finishes `timer`, if the census was on, with the decoded pixel size.
pub(crate) fn finish(
    timer: Option<DecodeTimer>,
    width: u32,
    height: u32,
    format: &'static str,
    filters: String,
    convert: Duration,
) {
    if let Some(timer) = timer {
        timer.finish(width, height, format, filters, convert);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep all process-wide census mutations in one test. Other unit tests do
    // not enable the census; no environment mutation is needed or permitted.
    #[test]
    fn timers_record_sizes_take_drains_and_reset_discards() {
        let previous = ENABLED.load(Ordering::Relaxed);
        if !enabled() {
            assert!(start(17).is_none());
            finish(
                None,
                3,
                5,
                "rgb",
                "[FlateDecode]".to_owned(),
                Duration::ZERO,
            );
            assert!(take().is_empty());
        }
        enable();
        assert!(enabled());
        reset();
        finish(
            start(17),
            3,
            5,
            "rgb",
            "[FlateDecode]".to_owned(),
            Duration::ZERO,
        );
        let rows = take();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].key, rows[0].width, rows[0].height), (17, 3, 5));
        assert_eq!(rows[0].bytes(), 60);
        assert_eq!(rows[0].format, "rgb");
        assert_eq!(rows[0].filters, "[FlateDecode]");
        assert_eq!(rows[0].convert, Duration::ZERO);
        assert!(take().is_empty());
        finish(start(23), 7, 11, "luma", String::new(), Duration::ZERO);
        reset();
        assert!(take().is_empty());
        ENABLED.store(previous, Ordering::Relaxed);
    }
}
