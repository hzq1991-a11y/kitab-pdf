//! Diagnostics collected before a scene can enter the rendering caches.
//!
//! Text extraction alone cannot prove that a page has drawable glyphs. Conversely,
//! empty outlines are normal for spaces and formatting characters. Keep those
//! cases separate so the router can reject a damaged scene without rejecting
//! ordinary whitespace or PDFs that omit ToUnicode.

use hayro::hayro_interpret::font::{GlyphId, OutlineError, OutlineGlyph};
use hayro::hayro_interpret::hayro_cmap::BfString;
use kurbo::BezPath;
use std::sync::Arc;

/// Counts for a single page, including recursively interpreted soft masks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneDiagnostics {
    pub outline_glyphs: usize,
    pub type3_glyphs: usize,
    /// A visible Unicode character mapped to the font's .notdef glyph.
    pub missing_glyphs: usize,
    /// A visible Unicode mapping whose program successfully drew no geometry.
    /// ClearScan OCR text can legitimately map to an empty embedded glyph.
    pub empty_visible_outlines: usize,
    /// An outline source was unavailable or its program failed to draw.
    pub failed_outlines: usize,
    /// Glyph selection consulted ambiguous embedded TrueType cmap ordering.
    pub ambiguous_cmap_glyphs: usize,
    /// No Unicode mapping is available; this does not imply a rendering failure.
    pub unmapped_glyphs: usize,
    /// A Type3 CharProc was missing or could not be decoded.
    pub failed_type3_glyphs: usize,
    pub unavailable_fonts: usize,
    pub failed_images: usize,
    pub unresolved_appearances: usize,
    /// Backdrop-dependent groups or compositing not representable by the scene.
    pub unsupported_compositing: usize,
}

impl SceneDiagnostics {
    pub fn observe_warning(&mut self, warning: hayro::hayro_interpret::InterpreterWarning) {
        use hayro::hayro_interpret::InterpreterWarning;
        match warning {
            InterpreterWarning::UnsupportedFont => self.unavailable_fonts += 1,
            InterpreterWarning::ImageDecodeFailure => self.failed_images += 1,
            InterpreterWarning::UnresolvedAnnotationAppearance => self.unresolved_appearances += 1,
            InterpreterWarning::UnsupportedTransparencyGroup => self.unsupported_compositing += 1,
            _ => {}
        }
    }

    /// Account one glyph once its cached metadata and outline outcome are known.
    pub(crate) fn observe_outline_outcome(
        &mut self,
        meta: OutlineMeta,
        outline: &Result<Option<Arc<BezPath>>, OutlineError>,
    ) {
        self.outline_glyphs += 1;
        self.ambiguous_cmap_glyphs += usize::from(meta.ambiguous);
        if meta.visible.is_none() {
            self.unmapped_glyphs += 1;
        }
        if meta.missing {
            self.missing_glyphs += 1;
        }
        match outline {
            Ok(Some(path)) if meta.visible == Some(true) && path.elements().is_empty() => {
                self.empty_visible_outlines += 1;
            }
            Err(_) => self.failed_outlines += 1,
            _ => {}
        }
    }

    pub fn observe_outline(
        &mut self,
        glyph: &OutlineGlyph,
        outline: &Result<Option<Arc<BezPath>>, OutlineError>,
    ) {
        self.observe_outline_outcome(OutlineMeta::for_glyph(glyph), outline);
    }

    /// Text that paints nothing at all (Tr 3), not clipping-only Tr 7: its
    /// missing ink is by design, so no outline is decoded or required. Hidden
    /// OCR text with a damaged mapping must not force a visible page to fall
    /// back; only the cmap-ordering signal applies.
    pub fn observe_invisible_outline(&mut self, glyph: &OutlineGlyph) {
        self.ambiguous_cmap_glyphs += usize::from(glyph.has_ambiguous_cmap());
    }

    pub fn merge(&mut self, other: Self) {
        self.outline_glyphs += other.outline_glyphs;
        self.type3_glyphs += other.type3_glyphs;
        self.missing_glyphs += other.missing_glyphs;
        self.empty_visible_outlines += other.empty_visible_outlines;
        self.failed_outlines += other.failed_outlines;
        self.ambiguous_cmap_glyphs += other.ambiguous_cmap_glyphs;
        self.unmapped_glyphs += other.unmapped_glyphs;
        self.failed_type3_glyphs += other.failed_type3_glyphs;
        self.unavailable_fonts += other.unavailable_fonts;
        self.failed_images += other.failed_images;
        self.unresolved_appearances += other.unresolved_appearances;
        self.unsupported_compositing += other.unsupported_compositing;
    }

    /// A concrete failure that requires an independent renderer.
    pub fn fallback_reason(&self) -> Option<&'static str> {
        if self.unavailable_fonts != 0 {
            Some("unavailable font")
        } else if self.ambiguous_cmap_glyphs != 0 {
            Some("ambiguous embedded font cmap")
        } else if self.missing_glyphs != 0 || self.failed_outlines != 0 {
            Some("missing glyph outline")
        } else if self.empty_visible_outlines != 0 && legacy_empty_outline_fallback() {
            Some("missing glyph outline")
        } else if self.failed_type3_glyphs != 0 {
            Some("invalid Type3 glyph program")
        } else if self.failed_images != 0 {
            Some("image decode failure")
        } else if self.unresolved_appearances != 0 {
            Some("unresolved annotation appearance")
        } else if self.unsupported_compositing != 0 {
            Some("unsupported PDF compositing")
        } else {
            None
        }
    }
}

/// Properties of one glyph occurrence that do not depend on its outline path.
/// The outline cache retains this summary beside cached geometry so repeated
/// glyphs do not repeat cmap/Unicode decoding in diagnostics.
#[derive(Clone, Copy)]
pub(crate) struct OutlineMeta {
    ambiguous: bool,
    visible: Option<bool>,
    missing: bool,
}

impl OutlineMeta {
    pub(crate) fn for_glyph(glyph: &OutlineGlyph) -> Self {
        let ambiguous = glyph.has_ambiguous_cmap();
        let visible = match glyph.as_unicode() {
            Some(BfString::Char(ch)) => Some(is_visible_character(ch)),
            Some(BfString::String(text)) => Some(text.chars().any(is_visible_character)),
            None => None,
        };
        let missing = visible != Some(false) && glyph.glyph_id() == GlyphId::NOTDEF;
        Self {
            ambiguous,
            visible,
            missing,
        }
    }
}

// A process-wide rollback for real-window A/B: retain the old routing of
// successfully decoded empty visible glyphs without changing outline decoding.
fn legacy_empty_outline_fallback() -> bool {
    static LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LEGACY.get_or_init(|| {
        std::env::var("KITAB_PDF_EMPTY_GLYPH_NATIVE").is_ok_and(|value| value == "0")
    })
}

// Unicode whitespace and default-ignorable formatting characters may advance
// the cursor while intentionally painting nothing. Variation selectors must not
// turn an otherwise valid page into a missing-glyph report.
fn is_visible_character(ch: char) -> bool {
    !ch.is_whitespace()
        && !ch.is_control()
        && !matches!(ch as u32,
            0x00ad | 0x034f | 0x061c | 0x115f..=0x1160 | 0x17b4..=0x17b5
            | 0x180b..=0x180f | 0x200b..=0x200f | 0x202a..=0x202e
            | 0x2060..=0x206f | 0x3164 | 0xfe00..=0xfe0f | 0xfeff | 0xffa0
            | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_and_default_ignorables_do_not_require_ink() {
        for ch in [' ', '\u{3000}', '\n', '\u{200d}', '\u{fe0f}', '\u{e0100}'] {
            assert!(!is_visible_character(ch), "{ch:?}");
        }
        for ch in ['中', '漢', 'あ', '한', 'A', '\u{20000}'] {
            assert!(is_visible_character(ch), "{ch:?}");
        }
    }

    #[test]
    fn unmapped_text_is_diagnostic_but_does_not_hide_valid_outlines() {
        let mut counts = SceneDiagnostics {
            unmapped_glyphs: 9,
            ..Default::default()
        };
        assert_eq!(counts.fallback_reason(), None);
        counts.merge(SceneDiagnostics {
            failed_type3_glyphs: 1,
            ..Default::default()
        });
        assert_eq!(
            counts.fallback_reason(),
            Some("invalid Type3 glyph program")
        );
    }

    #[test]
    fn ambiguous_cmap_in_a_child_scene_requires_independent_rendering() {
        let mut counts = SceneDiagnostics::default();
        counts.merge(SceneDiagnostics {
            outline_glyphs: 3,
            ambiguous_cmap_glyphs: 2,
            ..Default::default()
        });
        assert_eq!(counts.ambiguous_cmap_glyphs, 2);
        assert_eq!(counts.missing_glyphs, 0);
        assert_eq!(
            counts.fallback_reason(),
            Some("ambiguous embedded font cmap")
        );
    }
}
