/*!
Parsing the fonts of PDF files.

This crate turns PDF font dictionaries, together with their embedded font programs,
into fonts that can map character codes to glyphs and draw the outlines of those glyphs.

## Safety
This crate forbids unsafe code via a crate-level attribute.

## Cargo features
- `embed-fonts`: Embed a light-weight set of fonts (around 240KB) that can be used as a
  substitute for the 14 PDF standard fonts.
*/

#![forbid(unsafe_code)]
#![deny(missing_docs)]

use crate::cid::Type0Font;
use crate::generated::{
    glyph_names, mac_expert, mac_os_roman, mac_roman, standard, tex_glyph_names, win_ansi,
    zapf_dings,
};
use crate::true_type::TrueTypeFont;
use crate::type1::Type1Font;
use crate::util::{CacheKey, hash128};
use bitflags::bitflags;
use hayro_cmap::{BfString, CMap, CMapName, CharacterCollection};
use hayro_syntax::object::Name;
use hayro_syntax::object::String as PdfString;
use hayro_syntax::object::dict::keys::SUBTYPE;
use hayro_syntax::object::dict::keys::*;
use hayro_syntax::object::{Dict, Stream};
use kurbo::{BezPath, Vec2};
use outline::OutlineFont;
use program::FontProgram;
use rustc_hash::FxHashMap;
use skrifa::ScalerFont;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};

mod cid;
mod generated;
mod outline;
mod program;
mod standard_font;
mod true_type;
mod type1;
mod type3;
mod util;

pub use hayro_cmap;
pub use hayro_syntax;
pub use kurbo;
pub use outline::OutlineFontData;
pub use standard_font::StandardFont;
pub use type3::{Type3Font, Type3Glyph};

/// A callback function for resolving font queries.
///
/// The first argument is the raw data, the second argument is the index in case the font
/// is a TTC, otherwise it should be 0.
pub type FontResolverFn = Arc<dyn Fn(&FontQuery) -> Option<(FontData, u32)> + Send + Sync>;
/// A callback function for resolving cmap names to their files.
pub type CMapResolverFn = Arc<dyn Fn(CMapName<'_>) -> Option<&'static [u8]> + Send + Sync>;

/// Decode a textual PDF string, accepting the UTF-16BE form browsers write
/// next to the legacy byte form seen in older documents.
fn decode_pdf_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// A container for the bytes of a font file.
pub type FontData = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// The units per em that all outlines and metrics are scaled to.
pub const UNITS_PER_EM: f32 = 1000.0;

/// The ID of a glyph in a font.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphId(u32);

impl GlyphId {
    /// The ID of the `.notdef` glyph.
    pub const NOTDEF: Self = Self(0);

    /// Create a new glyph ID.
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Return the ID as a number.
    pub const fn to_u32(self) -> u32 {
        self.0
    }

    pub(crate) fn to_skrifa(self) -> skrifa::GlyphId {
        skrifa::GlyphId::new(self.0)
    }

    pub(crate) fn from_skrifa(glyph: skrifa::GlyphId) -> Self {
        Self(glyph.to_u32())
    }
}

/// A PDF font.
#[derive(Clone, Debug)]
pub struct Font<'a>(FontType<'a>);

impl<'a> Font<'a> {
    /// Map a character code to a glyph.
    pub fn map_code(&self, code: u32) -> GlyphId {
        match &self.0 {
            FontType::Type1(f) => {
                debug_assert!(code <= u8::MAX as u32);

                f.map_code(code as u8)
            }
            FontType::TrueType(t) => {
                debug_assert!(code <= u8::MAX as u32);

                t.map_code(code as u8)
            }
            FontType::Type0(t) => t.map_code(code),
            FontType::Type3(t) => {
                debug_assert!(code <= u8::MAX as u32);

                t.map_code(code as u8)
            }
        }
    }

    /// Map an encoded character to a glyph, preserving its source byte length.
    pub fn map_code_with_len(&self, code: u32, byte_len: usize) -> GlyphId {
        match &self.0 {
            FontType::Type0(t) => t.map_code_with_len(code, byte_len),
            _ => self.map_code(code),
        }
    }

    /// Return a glyph carrying the encoded character's source byte length.
    pub fn glyph_with_len(&self, glyph: GlyphId, char_code: u32, byte_len: usize) -> FontGlyph<'a> {
        let mut glyph = self.glyph(glyph, char_code);
        if let FontGlyph::Outline(outline) = &mut glyph {
            outline.byte_len = Some(byte_len);
            if outline.id == GlyphId::NOTDEF
                && let FontType::Type0(font) = &self.0
                && let Some((program, id)) = font.character_fallback(char_code, byte_len)
            {
                outline.program = program;
                outline.id = id;
                outline.hidden = false;
            }
        }
        glyph
    }

    /// Return the horizontal stretch for an encoded character of known length.
    pub fn glyph_stretch_with_len(&self, glyph: GlyphId, code: u32, byte_len: usize) -> f64 {
        match &self.0 {
            FontType::Type0(t) => t.glyph_stretch_with_len(glyph, code, byte_len),
            _ => self.glyph_stretch(glyph, code),
        }
    }

    /// Return the advance for an encoded character of known length.
    pub fn code_advance_with_len(&self, code: u32, byte_len: usize) -> Vec2 {
        match &self.0 {
            FontType::Type0(t) => t.code_advance_with_len(code, byte_len),
            _ => self.code_advance(code),
        }
    }

    /// Return the origin displacement for an encoded character of known length.
    pub fn origin_displacement_with_len(&self, code: u32, byte_len: usize) -> Vec2 {
        match &self.0 {
            FontType::Type0(t) => t.origin_displacement_with_len(code, byte_len),
            _ => self.origin_displacement(code),
        }
    }

    /// Return the glyph that a glyph ID refers to.
    pub fn glyph(&self, glyph: GlyphId, char_code: u32) -> FontGlyph<'a> {
        let font = match &self.0 {
            FontType::Type1(t) => OutlineFont::Type1(t.clone()),
            FontType::TrueType(t) => OutlineFont::TrueType(t.clone()),
            FontType::Type0(t) => OutlineFont::Type0(t.clone()),
            FontType::Type3(t) => {
                return FontGlyph::Type3(Type3Glyph::new(t.clone(), glyph, char_code));
            }
        };

        FontGlyph::Outline(OutlineGlyph::new(font, glyph, char_code))
    }

    /// Return the horizontal scale factor that stretches a glyph to the width the PDF
    /// font expects for it.
    pub fn glyph_stretch(&self, glyph: GlyphId, code: u32) -> f64 {
        match &self.0 {
            FontType::Type1(t) => t.glyph_stretch(glyph, code as u8),
            FontType::TrueType(t) => t.glyph_stretch(glyph, code as u8),
            FontType::Type0(t) => t.glyph_stretch(glyph, code),
            FontType::Type3(_) => 1.0,
        }
    }

    /// Return the advance of a character code.
    pub fn code_advance(&self, code: u32) -> Vec2 {
        match &self.0 {
            FontType::Type1(t) => {
                debug_assert!(code <= u8::MAX as u32);

                Vec2::new(t.glyph_width(code as u8).unwrap_or(0.0) as f64, 0.0)
            }
            FontType::TrueType(t) => {
                debug_assert!(code <= u8::MAX as u32);

                Vec2::new(t.glyph_width(code as u8) as f64, 0.0)
            }
            FontType::Type0(t) => t.code_advance(code),
            FontType::Type3(t) => {
                debug_assert!(code <= u8::MAX as u32);

                Vec2::new(t.glyph_width(code) as f64, 0.0)
            }
        }
    }

    /// Return the displacement of the glyph origin of a character code.
    pub fn origin_displacement(&self, code: u32) -> Vec2 {
        match &self.0 {
            FontType::Type1(_) => Vec2::default(),
            FontType::TrueType(_) => Vec2::default(),
            FontType::Type0(t) => t.origin_displacement(code),
            FontType::Type3(_) => Vec2::default(),
        }
    }

    /// Read the next character code from a string, returning the code and its length.
    pub fn read_code(&self, bytes: &[u8], offset: usize) -> (u32, usize) {
        match &self.0 {
            FontType::Type1(_) => (bytes[offset] as u32, 1),
            FontType::TrueType(_) => (bytes[offset] as u32, 1),
            FontType::Type0(t) => t.read_code(bytes, offset),
            FontType::Type3(_) => (bytes[offset] as u32, 1),
        }
    }

    /// Whether the font is written horizontally.
    pub fn is_horizontal(&self) -> bool {
        match &self.0 {
            FontType::Type1(_) => true,
            FontType::TrueType(_) => true,
            FontType::Type0(t) => t.is_horizontal(),
            FontType::Type3(_) => true,
        }
    }

    fn new(dict: &Dict<'a>, loader: &FontLoader<'_>) -> Option<Self> {
        let f_type = match dict.get::<Name<'_>>(SUBTYPE)?.deref() {
            TYPE1 | MM_TYPE1 => FontType::Type1(Arc::new(Type1Font::new(dict, loader)?)),
            // PDFBOX-5463: PDF viewers seem to accept OpenType as well.
            TRUE_TYPE | OPEN_TYPE => {
                FontType::TrueType(Arc::new(TrueTypeFont::new(dict, loader)?))
            }
            TYPE0 => FontType::Type0(Arc::new(Type0Font::new(dict, loader)?)),
            TYPE3 => FontType::Type3(Rc::new(Type3Font::new(dict, loader.cmap_resolver)?)),
            _ => return None,
        };

        Some(Self(f_type))
    }

    fn new_standard(standard_font: StandardFont, loader: &ProgramLoader<'_>) -> Option<Self> {
        let font = Type1Font::new_standard(standard_font, loader)?;

        Some(Self(FontType::Type1(Arc::new(font))))
    }
}

/// A cache for the fonts of a document and the font programs they use, so that each of
/// them is only loaded once.
///
/// With [`Self::new_for_document`], successfully parsed outline fonts are also kept in
/// a bounded, shared LRU keyed by the PDF's process-unique instance id, so compiling
/// another page of the same document does not re-parse the same font dictionaries,
/// `/W` arrays or ToUnicode CMaps. Type3 fonts are document-borrowed and are never shared.
#[derive(Clone)]
pub struct FontCache<'a> {
    inner: Rc<FontCacheInner<'a>>,
    document: Option<u64>,
}

impl Default for FontCache<'_> {
    fn default() -> Self {
        Self {
            inner: Rc::new(FontCacheInner::default()),
            document: None,
        }
    }
}

fn resolver_ptr<T: ?Sized>(resolver: &Arc<T>) -> usize {
    Arc::as_ptr(resolver) as *const () as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ParsedFontKey {
    document: u64,
    dict: u128,
    font_resolver: usize,
    cmap_resolver: usize,
}

#[derive(Clone)]
enum CachedOutlineFont {
    Type1(Arc<Type1Font>),
    TrueType(Arc<TrueTypeFont>),
    Type0(Arc<Type0Font>),
}

impl CachedOutlineFont {
    fn from_font(font: &Font<'_>) -> Option<Self> {
        match &font.0 {
            FontType::Type1(font) => Some(Self::Type1(Arc::clone(font))),
            FontType::TrueType(font) => Some(Self::TrueType(Arc::clone(font))),
            FontType::Type0(font) => Some(Self::Type0(Arc::clone(font))),
            FontType::Type3(_) => None,
        }
    }

    fn into_font<'a>(self) -> Font<'a> {
        Font(match self {
            Self::Type1(font) => FontType::Type1(font),
            Self::TrueType(font) => FontType::TrueType(font),
            Self::Type0(font) => FontType::Type0(font),
        })
    }

    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Type1(font) => font.estimated_bytes(),
            Self::TrueType(font) => font.estimated_bytes(),
            Self::Type0(font) => font.estimated_bytes(),
        }
    }
}

struct ParsedFontEntry {
    font: CachedOutlineFont,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct ParsedFontCache {
    entries: FxHashMap<ParsedFontKey, ParsedFontEntry>,
    order: VecDeque<(ParsedFontKey, u64)>,
    bytes: usize,
    tick: u64,
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
}

/// Counters and occupancy of the shared parsed-outline-font cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParsedFontCacheStats {
    /// Font lookups answered by a cached parsed outline font.
    pub hits: u64,
    /// Document-scoped font lookups that were not cached.
    pub misses: u64,
    /// Parsed fonts inserted into the cache.
    pub inserts: u64,
    /// Entries evicted by the byte or entry-count budget.
    pub evictions: u64,
    /// Cached parsed fonts.
    pub entries: usize,
    /// Approximate bytes retained (programs, widths, maps and CMaps).
    pub bytes: usize,
}

const PARSED_FONT_CACHE_BUDGET: usize = 48 * 1024 * 1024;
const PARSED_FONT_CACHE_MAX_ENTRY: usize = 24 * 1024 * 1024;
const PARSED_FONT_CACHE_MAX_ENTRIES: usize = 512;

static PARSED_FONT_CACHE: LazyLock<Mutex<ParsedFontCache>> =
    LazyLock::new(|| Mutex::new(ParsedFontCache::default()));

fn compact_parsed_font_order(cache: &mut ParsedFontCache) {
    let entries = &cache.entries;
    cache
        .order
        .retain(|(key, tick)| entries.get(key).is_some_and(|entry| entry.tick == *tick));
}

fn parsed_font_cache_get(key: ParsedFontKey) -> Option<CachedOutlineFont> {
    let mut cache = PARSED_FONT_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some(entry) = cache.entries.get(&key) else {
        cache.misses += 1;
        return None;
    };
    let font = entry.font.clone();
    cache.hits += 1;
    cache.tick += 1;
    let tick = cache.tick;
    if let Some(entry) = cache.entries.get_mut(&key) {
        entry.tick = tick;
    }
    cache.order.push_back((key, tick));
    if cache.order.len() > cache.entries.len().saturating_mul(2) + 64 {
        compact_parsed_font_order(&mut cache);
    }
    Some(font)
}

fn parsed_font_cache_insert(key: ParsedFontKey, font: CachedOutlineFont) {
    let bytes = font.estimated_bytes();
    if bytes > PARSED_FONT_CACHE_MAX_ENTRY {
        return;
    }
    let mut cache = PARSED_FONT_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if cache.entries.contains_key(&key) {
        return;
    }
    if cache.order.len() > cache.entries.len().saturating_mul(2) + 64 {
        compact_parsed_font_order(&mut cache);
    }
    while cache.bytes + bytes > PARSED_FONT_CACHE_BUDGET
        || cache.entries.len() >= PARSED_FONT_CACHE_MAX_ENTRIES
    {
        let Some((candidate, candidate_tick)) = cache.order.pop_front() else {
            break;
        };
        let current = cache.entries.get(&candidate).map(|entry| entry.tick);
        if current == Some(candidate_tick)
            && let Some(removed) = cache.entries.remove(&candidate)
        {
            cache.bytes -= removed.bytes;
            cache.evictions += 1;
        }
    }
    cache.tick += 1;
    let tick = cache.tick;
    cache.bytes += bytes;
    cache.entries.insert(
        key,
        ParsedFontEntry {
            font,
            bytes,
            tick,
        },
    );
    cache.inserts += 1;
    cache.order.push_back((key, tick));
}

/// Snapshot the shared parsed-outline-font cache counters and occupancy.
pub fn parsed_font_cache_stats() -> ParsedFontCacheStats {
    let cache = PARSED_FONT_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    ParsedFontCacheStats {
        hits: cache.hits,
        misses: cache.misses,
        inserts: cache.inserts,
        evictions: cache.evictions,
        entries: cache.entries.len(),
        bytes: cache.bytes,
    }
}

/// Drop every parsed outline font and reset the counters.
///
/// For probes and tests that want a cold cache baseline.
pub fn clear_parsed_font_cache() {
    let mut cache = PARSED_FONT_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *cache = ParsedFontCache::default();
}

/// Drop every parsed font cached for a closed document.
///
/// The cache is bounded even without this call; releasing on document close returns
/// retained font programs and CMaps immediately.
pub fn release_document_fonts(document: u64) {
    let mut cache = PARSED_FONT_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let before = cache.bytes;
    cache.entries.retain(|key, _| key.document != document);
    cache.bytes = cache
        .entries
        .values()
        .map(|entry| entry.bytes)
        .sum::<usize>();
    // The removed document may own most of the use records even though the
    // remaining live entries fit below both budgets.
    compact_parsed_font_order(&mut cache);
    debug_assert!(cache.bytes <= before);
}

impl<'a> FontCache<'a> {
    /// Create a new, empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a cache for one PDF document.
    ///
    /// `document` must be unique for the lifetime of the process (for example
    /// `Pdf::instance_id()`). Parsed outline fonts then persist across interpreter
    /// invocations for that document, bounded by the shared LRU.
    pub fn new_for_document(document: u64) -> Self {
        Self {
            inner: Rc::new(FontCacheInner::default()),
            document: Some(document),
        }
    }

    /// Return the font described by a font dictionary.
    pub fn font(
        &self,
        dict: &Dict<'a>,
        font_resolver: &FontResolverFn,
        cmap_resolver: &CMapResolverFn,
    ) -> Option<Font<'a>> {
        let key = dict.cache_key();

        if let Some(font) = self.inner.fonts.borrow().get(&key) {
            return font.clone();
        }

        if let Some(document) = self.document {
            let parsed_key = ParsedFontKey {
                document,
                dict: key,
                font_resolver: resolver_ptr(font_resolver),
                cmap_resolver: resolver_ptr(cmap_resolver),
            };
            if let Some(cached) = parsed_font_cache_get(parsed_key) {
                let font = Some(cached.into_font());
                self.inner.fonts.borrow_mut().insert(key, font.clone());
                return font;
            }
            let loader = FontLoader {
                programs: self.program_loader(font_resolver),
                cmap_resolver,
            };
            let font = Font::new(dict, &loader);
            if let Some(cached) = font.as_ref().and_then(CachedOutlineFont::from_font) {
                parsed_font_cache_insert(parsed_key, cached);
            }
            self.inner.fonts.borrow_mut().insert(key, font.clone());
            return font;
        }

        let loader = FontLoader {
            programs: self.program_loader(font_resolver),
            cmap_resolver,
        };
        let font = Font::new(dict, &loader);
        self.inner.fonts.borrow_mut().insert(key, font.clone());

        font
    }

    /// Return one of the 14 standard fonts.
    pub fn standard_font(
        &self,
        font: StandardFont,
        font_resolver: &FontResolverFn,
    ) -> Option<Font<'a>> {
        Font::new_standard(font, &self.program_loader(font_resolver))
    }

    fn program_loader<'l>(&'l self, font_resolver: &'l FontResolverFn) -> ProgramLoader<'l> {
        ProgramLoader {
            font_resolver,
            cache: &self.inner.programs,
        }
    }
}

/// A cache for hinting font programs.
#[derive(Clone, Default)]
pub struct HintingCache(Rc<RefCell<HintedScalers>>);

impl HintingCache {
    /// Create a new, empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get_or_insert_with(
        &self,
        program: u128,
        ppem: f32,
        f: impl FnOnce() -> Option<ScalerFont>,
    ) -> Option<Rc<ScalerFont>> {
        let key = (program, ppem.to_bits());

        if let Some(scaler) = self.0.borrow().get(&key) {
            return scaler.clone();
        }

        let scaler = f().map(Rc::new);
        self.0.borrow_mut().insert(key, scaler.clone());

        scaler
    }
}

/// A glyph of a [`Font`].
#[derive(Clone, Debug)]
pub enum FontGlyph<'a> {
    /// A glyph defined by an outline.
    Outline(OutlineGlyph),
    /// A glyph of a Type 3 font, defined by a content stream of the font.
    Type3(Type3Glyph<'a>),
}

/// A glyph defined by an outline.
#[derive(Clone, Debug)]
pub struct OutlineGlyph {
    id: GlyphId,
    program: FontProgram,
    hidden: bool,
    font: OutlineFont,
    char_code: u32,
    byte_len: Option<usize>,
}

/// A glyph program could not provide a complete outline.
#[derive(Clone, Debug)]
pub enum OutlineError {
    /// No outline source, invalid glyph index, or unreadable glyph metadata.
    Unavailable,
    /// The glyph program failed while drawing; no partial path is returned.
    Decode(skrifa::ScaleError),
}

impl OutlineGlyph {
    /// Decode a complete outline in 1000-unit font space.
    ///
    /// `Ok(None)` denotes an intentionally hidden glyph. `Ok(Some(path))`
    /// denotes a successful draw, including a legitimate empty glyph program.
    pub fn try_outline(&self) -> Result<Option<BezPath>, OutlineError> {
        if self.hidden {
            Ok(None)
        } else {
            self.program.try_outline(self.id).map(Some)
        }
    }

    /// Return the outline of the glyph, assuming an upem value of 1000.
    /// Use `try_outline` to distinguish an empty glyph from a decoding failure.
    pub fn outline(&self) -> BezPath {
        self.try_outline().ok().flatten().unwrap_or_default()
    }

    /// Return the outline of the glyph hinted at `ppem`, or `None` if its font can't be hinted.
    pub fn hinted_outline(&self, ppem: f32, cache: &HintingCache) -> Option<BezPath> {
        if self.hidden {
            return Some(BezPath::new());
        }

        self.program.hinted_outline(self.id, ppem, cache)
    }

    /// Return the identifier of the glyph. You can use this to calculate the cache key
    /// for the outline of the glyph.
    pub fn identifier(&self) -> GlyphIdentifier {
        GlyphIdentifier {
            program: self.program.clone(),
            glyph: (!self.hidden).then_some(self.id),
        }
    }

    /// Returns the Unicode code point for this glyph, if available.
    pub fn as_unicode(&self) -> Option<BfString> {
        self.font
            .char_code_to_unicode(self.char_code, self.byte_len)
    }

    /// Get raw font bytes and metadata for downstream use.
    ///
    /// Returns `None` for Type1 fonts.
    pub fn font_data(&self) -> Option<OutlineFontData> {
        let mut data = self.font.font_data()?;
        if self.program.content_hash() == self.font.program().content_hash() {
            return Some(data);
        }
        // A per-character substitute may have a different glyph order and face.
        // Cache and rendering consumers must see the program that selected id.
        data.data = self.program.data().clone();
        data.cache_key = self.program.content_hash();
        data.weight = self.program.weight();
        data.is_italic = self.program.is_italic();
        data.is_monospace = self.program.is_monospace();
        Some(data)
    }

    /// Get the glyph ID within the font.
    pub fn glyph_id(&self) -> GlyphId {
        self.id
    }

    /// Whether selecting this glyph consulted an ambiguous embedded format 4 cmap.
    ///
    /// The glyph can have a valid nonzero ID and still be the wrong character.
    /// Consumers must use an independent renderer instead of caching its artwork.
    /// Embedded CID fonts that select IDs directly do not consult this cmap.
    pub fn has_ambiguous_cmap(&self) -> bool {
        match &self.font {
            OutlineFont::TrueType(font) => font.has_ambiguous_cmap(self.char_code as u8),
            _ => false,
        }
    }

    /// Get the original character code that selected this glyph.
    pub fn char_code(&self) -> u32 {
        self.char_code
    }

    /// Return the source byte length when this glyph was created by length-aware decoding.
    pub fn char_code_len(&self) -> Option<usize> {
        self.byte_len
    }

    /// Return the PDF width stretch using the program that actually draws this glyph.
    pub fn pdf_stretch(&self) -> f64 {
        match &self.font {
            OutlineFont::Type0(font) => font.glyph_stretch_for_program(
                self.id,
                self.char_code,
                self.byte_len,
                &self.program,
            ),
            OutlineFont::Type1(font) => font.glyph_stretch(self.id, self.char_code as u8),
            OutlineFont::TrueType(font) => font.glyph_stretch(self.id, self.char_code as u8),
        }
    }

    /// Get the advance width for this glyph.
    ///
    /// The advance width is how far to move horizontally after drawing
    /// this glyph before drawing the next one.
    pub fn advance_width(&self) -> Option<f32> {
        self.font.glyph_advance_width(self.char_code, self.byte_len)
    }

    fn new(font: OutlineFont, id: GlyphId, char_code: u32) -> Self {
        Self {
            id,
            program: font.program(),
            hidden: id == GlyphId::NOTDEF && font.hides_notdef(),
            font,
            char_code,
            byte_len: None,
        }
    }
}

/// An identifier that uniquely identifies the outline of a glyph, for caching purposes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GlyphIdentifier {
    program: FontProgram,
    glyph: Option<GlyphId>,
}

impl GlyphIdentifier {
    /// Return the cache key of the glyph.
    pub fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

/// A query for a font.
#[derive(Hash)]
pub enum FontQuery {
    /// A query for one of the 14 PDF standard fonts.
    Standard(StandardFont),
    /// A query for a font that is not embedded in the PDF file.
    ///
    /// Note that this type of query is currently not supported,
    /// but will be implemented in the future.
    Fallback(FallbackFontQuery),
}

/// A query for a font with specific properties.
#[derive(Debug, Clone, Hash)]
pub struct FallbackFontQuery {
    /// The postscript name of the font.
    pub post_script_name: Option<String>,
    /// The name of the font.
    pub font_name: Option<String>,
    /// The family of the font.
    pub font_family: Option<String>,
    /// The stretch of the font.
    pub font_stretch: FontStretch,
    /// The weight of the font.
    pub font_weight: u32,
    /// Whether the font is monospaced.
    pub is_fixed_pitch: bool,
    /// Whether the font is serif.
    pub is_serif: bool,
    /// Whether the font is italic.
    pub is_italic: bool,
    /// Whether the font is bold.
    pub is_bold: bool,
    /// Whether the font is small cap.
    pub is_small_cap: bool,
    /// The character collection (registry/ordering) if this is a CID font.
    pub character_collection: Option<CharacterCollection>,
    /// A character the resolved font must contain, for per-character fallback.
    /// `None` selects the initial substitute using the font's family and style.
    pub required_unicode: Option<char>,
}

impl FallbackFontQuery {
    pub(crate) fn new(dict: &Dict<'_>) -> Self {
        let descriptor = dict.get::<Dict<'_>>(FONT_DESC);
        Self::new_with_descriptor(dict, descriptor.as_ref())
    }

    /// Build a query from a font dictionary whose descriptor may live in a
    /// different dictionary, as it does for the descendant of a Type0 font.
    pub(crate) fn new_with_descriptor(dict: &Dict<'_>, descriptor: Option<&Dict<'_>>) -> Self {
        let post_script_name = dict
            .get::<Name<'_>>(BASE_FONT)
            .map(|n| strip_subset_prefix(n.as_str()).to_string());

        let mut data = Self {
            post_script_name,
            ..Default::default()
        };

        if let Some(descriptor) = descriptor {
            data.font_name = descriptor
                .get::<Name<'_>>(FONT_NAME)
                .map(|n| strip_subset_prefix(n.as_str()).to_string());
            data.font_family = descriptor
                .get::<PdfString<'_>>(FONT_FAMILY)
                .map(|s| decode_pdf_text(s.as_bytes()))
                .or_else(|| {
                    descriptor
                        .get::<Name<'_>>(FONT_FAMILY)
                        .map(|n| n.as_str().to_string())
                });
            data.font_stretch = descriptor
                .get::<Name<'_>>(FONT_STRETCH)
                .map(|n| FontStretch::from_string(n.as_str()))
                .unwrap_or(FontStretch::Normal);
            data.font_weight = descriptor.get::<u32>(FONT_WEIGHT).unwrap_or(400);

            if let Some(flags) = descriptor
                .get::<u32>(FLAGS)
                .map(FontFlags::from_bits_truncate)
            {
                data.is_fixed_pitch = flags.contains(FontFlags::FIXED_PITCH);
                data.is_serif = flags.contains(FontFlags::SERIF);
                data.is_italic = flags.contains(FontFlags::ITALIC);
                data.is_bold = flags.contains(FontFlags::FORCE_BOLD);
                data.is_small_cap = flags.contains(FontFlags::SMALL_CAP);
            }
        }

        data.is_italic |= data
            .post_script_name
            .as_ref()
            .is_some_and(|s| s.contains("Italic"));

        data.is_bold |= data
            .post_script_name
            .as_ref()
            .is_some_and(|s| s.contains("Bold"));

        data
    }

    /// Do a best-effort fallback to the 14 standard fonts based on the query.
    pub fn pick_standard_font(&self) -> StandardFont {
        if self.is_fixed_pitch {
            match (self.is_bold, self.is_italic) {
                (true, true) => StandardFont::CourierBoldOblique,
                (true, false) => StandardFont::CourierBold,
                (false, true) => StandardFont::CourierOblique,
                (false, false) => StandardFont::Courier,
            }
        } else if !self.is_serif {
            match (self.is_bold, self.is_italic) {
                (true, true) => StandardFont::HelveticaBoldOblique,
                (true, false) => StandardFont::HelveticaBold,
                (false, true) => StandardFont::HelveticaOblique,
                (false, false) => StandardFont::Helvetica,
            }
        } else {
            match (self.is_bold, self.is_italic) {
                (true, true) => StandardFont::TimesBoldItalic,
                (true, false) => StandardFont::TimesBold,
                (false, true) => StandardFont::TimesItalic,
                (false, false) => StandardFont::TimesRoman,
            }
        }
    }
}

impl Default for FallbackFontQuery {
    fn default() -> Self {
        Self {
            post_script_name: None,
            font_name: None,
            font_family: None,
            font_stretch: FontStretch::Normal,
            font_weight: 400,
            is_fixed_pitch: false,
            is_serif: false,
            is_italic: false,
            is_bold: false,
            is_small_cap: false,
            character_collection: None,
            required_unicode: None,
        }
    }
}

/// The font stretch.
#[derive(Debug, Copy, Clone, Hash)]
pub enum FontStretch {
    /// Normal.
    Normal,
    /// Ultra condensed.
    UltraCondensed,
    /// Extra condensed.
    ExtraCondensed,
    /// Condensed.
    Condensed,
    /// Semi condensed.
    SemiCondensed,
    /// Semi expanded.
    SemiExpanded,
    /// Expanded.
    Expanded,
    /// Extra expanded.
    ExtraExpanded,
    /// Ultra expanded.
    UltraExpanded,
}

impl FontStretch {
    fn from_string(s: &str) -> Self {
        match s {
            "UltraCondensed" => Self::UltraCondensed,
            "ExtraCondensed" => Self::ExtraCondensed,
            "Condensed" => Self::Condensed,
            "SemiCondensed" => Self::SemiCondensed,
            "SemiExpanded" => Self::SemiExpanded,
            "Expanded" => Self::Expanded,
            "ExtraExpanded" => Self::ExtraExpanded,
            "UltraExpanded" => Self::UltraExpanded,
            _ => Self::Normal,
        }
    }
}

#[derive(Default)]
struct FontCacheInner<'a> {
    fonts: RefCell<FxHashMap<u128, Option<Font<'a>>>>,
    programs: ProgramMap,
}

type ProgramMap = RefCell<FxHashMap<u128, Option<FontProgram>>>;
type HintedScalers = FxHashMap<(u128, u32), Option<Rc<ScalerFont>>>;

pub(crate) struct FontLoader<'l> {
    pub(crate) programs: ProgramLoader<'l>,
    pub(crate) cmap_resolver: &'l CMapResolverFn,
}

pub(crate) struct ProgramLoader<'l> {
    font_resolver: &'l FontResolverFn,
    cache: &'l ProgramMap,
}

impl ProgramLoader<'_> {
    pub(crate) fn load(&self, stream: &Stream<'_>) -> Option<FontProgram> {
        let key = hash128(&("font program", stream.cache_key()));

        self.get_or_insert_with(key, || {
            FontProgram::new(Arc::new(stream.decoded_data().ok()?.into_owned()), 0)
        })
    }

    pub(crate) fn resolve(&self, query: &FontQuery) -> Option<FontProgram> {
        let key = hash128(&("resolved font program", query));

        self.get_or_insert_with(key, || {
            let (data, index) = (self.font_resolver)(query)?;
            FontProgram::new(data, index)
        })
    }

    fn get_or_insert_with(
        &self,
        key: u128,
        f: impl FnOnce() -> Option<FontProgram>,
    ) -> Option<FontProgram> {
        if let Some(program) = self.cache.borrow().get(&key) {
            return program.clone();
        }

        let program = f();
        self.cache.borrow_mut().insert(key, program.clone());

        program
    }
}

#[derive(Clone, Debug)]
enum FontType<'a> {
    Type1(Arc<Type1Font>),
    TrueType(Arc<TrueTypeFont>),
    Type0(Arc<Type0Font>),
    Type3(Rc<Type3Font<'a>>),
}

#[derive(Debug)]
enum Encoding {
    Standard,
    MacRoman,
    WinAnsi,
    MacExpert,
    BuiltIn,
}

impl Encoding {
    fn map_code(&self, code: u8) -> Option<&'static str> {
        if code == 0 {
            return Some(".notdef");
        }
        match self {
            Self::Standard => standard::get(code),
            Self::MacRoman => mac_roman::get(code).or_else(|| mac_os_roman::get(code)),
            Self::WinAnsi => win_ansi::get(code),
            Self::MacExpert => mac_expert::get(code),
            Self::BuiltIn => None,
        }
    }
}

bitflags! {
    /// Bitflags describing various characteristics of fonts.
    #[derive(Debug)]
    pub(crate) struct FontFlags: u32 {
        const FIXED_PITCH = 1 << 0;
        const SERIF = 1 << 1;
        const SYMBOLIC = 1 << 2;
        const SCRIPT = 1 << 3;
        const NON_SYMBOLIC = 1 << 5;
        const ITALIC = 1 << 6;
        const ALL_CAP = 1 << 16;
        const SMALL_CAP = 1 << 17;
        const FORCE_BOLD = 1 << 18;
    }
}

pub(crate) fn stretch_factor(expected_width: f32, actual_width: f32) -> f64 {
    if actual_width != 0.0 && actual_width != expected_width {
        f64::from(expected_width / actual_width)
    } else {
        1.0
    }
}

/// Strip the 6-character subset prefix from a PostScript font name.
///
/// PDF subset fonts use names like "ABCDEF+TimesNewRoman". This function
/// returns `TimesNewRoman` from such a name, or the original name if no
/// valid prefix is found.
pub(crate) fn strip_subset_prefix(name: &str) -> &str {
    match name.split_once('+') {
        Some((prefix, rest)) if prefix.len() == 6 => rest,
        _ => name,
    }
}

/// Convert a glyph name to its Unicode value, if possible, as described in the Adobe Glyph List
/// Specification (<https://github.com/adobe-type-tools/agl-specification>), with the AGL
/// extended by glyph names used in the Computer Modern and AMS fonts.
pub(crate) fn glyph_name_to_unicode(name: &str, is_zapf_dingbats: bool) -> Option<BfString> {
    let base = name.split('.').next().unwrap_or_default();
    let mut out = String::new();

    for component in base.split('_') {
        if let Some(c) = is_zapf_dingbats
            .then(|| zapf_dings::glyph_name_to_unicode(component))
            .flatten()
        {
            out.push(c);
        } else if let Some(unicode_str) =
            glyph_names::get(component).or_else(|| tex_glyph_names::get(component))
        {
            out.push_str(unicode_str);
        } else if let Some(unicode_str) = uni_component(component) {
            out.push_str(&unicode_str);
        } else if let Some(c) = u_component(component) {
            out.push(c);
        }
    }

    bf_string_from_str(&out)
}

fn uni_component(component: &str) -> Option<String> {
    let digits = component.strip_prefix("uni")?.as_bytes();

    if digits.is_empty() || digits.len() % 4 != 0 {
        return None;
    }

    digits
        .as_chunks::<4>()
        .0
        .iter()
        .map(|group| char::from_u32(parse_uppercase_hex(group)?))
        .collect()
}

fn u_component(component: &str) -> Option<char> {
    let digits = component.strip_prefix('u')?.as_bytes();

    if !(4..=6).contains(&digits.len()) {
        return None;
    }

    char::from_u32(parse_uppercase_hex(digits)?)
}

fn parse_uppercase_hex(digits: &[u8]) -> Option<u32> {
    digits.iter().try_fold(0_u32, |value, digit| {
        let digit = match digit {
            b'0'..=b'9' => digit - b'0',
            b'A'..=b'F' => digit - b'A' + 10,
            _ => return None,
        };

        Some(value * 16 + u32::from(digit))
    })
}

fn bf_string_from_str(s: &str) -> Option<BfString> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(BfString::Char(c)),
        (Some(_), Some(_)) => Some(BfString::String(s.to_string())),
        (None, _) => None,
    }
}

pub(crate) fn unicode_from_name(name: &str) -> Option<char> {
    let convert = |input: &str| u32::from_str_radix(input, 16).ok().and_then(char::from_u32);

    name.starts_with("uni")
        .then(|| name.get(3..).and_then(convert))
        .or_else(|| {
            name.starts_with("u")
                .then(|| name.get(1..).and_then(convert))
        })
        .flatten()
}

pub(crate) fn read_to_unicode(dict: &Dict<'_>, cmap_resolver: &CMapResolverFn) -> Option<CMap> {
    dict.get::<Stream<'_>>(TO_UNICODE)
        .and_then(|s| s.decoded_data().ok())
        // See PDFJS-11915, where `Identity-H` is used for `ToUnicode`. I don't
        // believe it's valid, but at least mupdf seems to be able to deal with it.
        .or_else(|| {
            dict.get::<Name<'_>>(TO_UNICODE)
                .and_then(|name| (cmap_resolver)(CMapName::from_bytes(name.as_ref())))
                .map(|d| Cow::Owned(d.to_vec()))
        })
        .and_then(|data| {
            let cmap_resolver = cmap_resolver.clone();
            CMap::parse(&data, move |name| (cmap_resolver)(name))
        })
}

// When mapping to glyphs, some fonts might only have a glyph for the "normalized"
// name.
pub(crate) fn normalized_glyph_name(mut name: &str) -> &str {
    if name == "nbspace" {
        name = "space";
    }

    if name == "sfthyphen" {
        name = "hyphen";
    }

    name
}

#[cfg(test)]
mod tests {
    use super::glyph_name_to_unicode;
    use hayro_cmap::BfString;

    fn map(name: &str) -> Option<String> {
        glyph_name_to_unicode(name, false).map(|unicode| match unicode {
            BfString::Char(c) => c.to_string(),
            BfString::String(s) => s,
        })
    }

    #[test]
    fn agl_specification_examples() {
        assert_eq!(map("Lcommaaccent").as_deref(), Some("\u{013B}"));
        assert_eq!(map("uni20AC0308").as_deref(), Some("\u{20AC}\u{0308}"));
        assert_eq!(map("u1040C").as_deref(), Some("\u{1040C}"));
        assert_eq!(map("uniD801DC0C"), None);
        assert_eq!(map("uni20ac"), None);
        assert_eq!(
            map("Lcommaaccent_uni20AC0308_u1040C.alternate").as_deref(),
            Some("\u{013B}\u{20AC}\u{0308}\u{1040C}")
        );
        assert_eq!(map("foo"), None);
        assert_eq!(map(".notdef"), None);
    }

    #[test]
    fn components() {
        assert_eq!(map("dalethatafpatah").as_deref(), Some("\u{05D3}\u{05B2}"));
        assert_eq!(map("hyphen.case").as_deref(), Some("-"));
        assert_eq!(map("f_f_l").as_deref(), Some("ffl"));
        assert_eq!(map("f_g102").as_deref(), Some("f"));
        assert_eq!(map("uni000A0020").as_deref(), Some("\n "));
        assert_eq!(map("u41"), None);
        assert_eq!(map("u110000"), None);
    }
}
